//! The documents the sidebar lists under their project, and the notice when one arrives.
use serde_json::Value;

/// One document of one computer, as the `list` answer gives it.
#[derive(Clone, Debug, PartialEq)]
pub struct DocRow {
    /// "" is this computer.
    pub machine: String,
    pub id: String,
    pub project: String,
    pub title: String,
    /// The session that showed it.
    pub by: Option<String>,
    pub new: bool,
    pub shown: u64,
    /// How the showing agent asked for it to open ("beside" or "tab"), and which ask this is.
    pub open: Option<String>,
    pub open_seq: u64,
    /// The app draws it in a cell itself; otherwise it opens in a pane running `pctl view` (PDF,
    /// Office, folders) until the app can convert.
    pub native: bool,
    /// What the file really is (`document`, `page`, `image`, `pdf`, `other`), how many versions
    /// the person can compare (1 or 2), its size, and whether it was taken off the lists.
    pub kind: String,
    pub path: String,
    pub versions: u8,
    pub size: u64,
    /// Changes with the file's content, finer than `shown`.
    pub rev: String,
    pub done: bool,
    /// A PDF of another computer that its owner draws for this terminal (`doc_picture`): set by the
    /// app when the list arrives, from what that computer can do and what this terminal draws.
    pub drawn_there: bool,
}

impl DocRow {
    /// A page, a picture or a PDF of this computer that has a renderer: the app shows a card (a
    /// page or picture is shown by the browser; a PDF is drawn in the card, page by page).
    /// Whether the computer that holds it opens it on `pctl show --open` (`docs::owner_shows`):
    /// a page or a picture, or a text file this app draws.
    pub fn owner_opens(&self) -> bool {
        matches!(self.kind.as_str(), "page" | "image") || self.native
    }
    pub fn card(&self) -> bool {
        match self.kind.as_str() {
            "page" | "image" => true,
            "pdf" => {
                if self.machine.is_empty() {
                    super::pdf::available()
                } else {
                    self.drawn_there
                }
            }
            _ => false,
        }
    }
}

/// The `docs` of a `list` answer.
pub fn parse(machine: &str, answer: &Value) -> Vec<DocRow> {
    parse_key(machine, answer, "docs")
}
/// The `docs_done` of a `list` answer: the documents taken off the lists, for the gallery.
pub fn parse_done(machine: &str, answer: &Value) -> Vec<DocRow> {
    parse_key(machine, answer, "docs_done")
}
fn parse_key(machine: &str, answer: &Value, key: &str) -> Vec<DocRow> {
    answer[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| {
            Some(DocRow {
                machine: machine.into(),
                id: d["id"].as_str()?.into(),
                project: d["project"].as_str()?.into(),
                // Untrusted text from another computer: no control characters on our screen.
                title: d["title"]
                    .as_str()?
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect(),
                by: d["by"].as_str().map(String::from),
                new: d["new"].as_bool().unwrap_or(false),
                shown: d["shown"].as_u64().unwrap_or(0),
                open: d["open"].as_str().map(String::from),
                open_seq: d["open_seq"].as_u64().unwrap_or(0),
                native: d["dir"] != true
                    && crate::docs::shows_natively(d["path"].as_str().unwrap_or_default()),
                kind: match d["kind"].as_str() {
                    Some(k @ ("document" | "page" | "image" | "pdf")) => k.into(),
                    _ => "other".into(),
                },
                path: d["path"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect(),
                versions: if d["previous"].is_object() { 2 } else { 1 },
                size: d["size"].as_u64().unwrap_or(0),
                rev: d["rev"].as_str().unwrap_or_default().into(),
                done: d["done"] == true,
                drawn_there: false,
            })
        })
        .collect()
}

/// The documents in `now` that are new and were not new in `before`: not listed, already read,
/// or shown again since. A computer seen for the first time announces nothing.
pub fn arrivals<'a>(before: &[DocRow], now: &'a [DocRow], watched: bool) -> Vec<&'a DocRow> {
    if !watched {
        return vec![];
    }
    now.iter()
        .filter(|d| d.new)
        .filter(|d| {
            !before
                .iter()
                .any(|b| b.id == d.id && b.new && b.shown == d.shown)
        })
        .collect()
}

/// The terminal cells `s` takes (a character outside ASCII counts as two).
pub fn cells(s: &str) -> usize {
    s.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum()
}

/// `s` cut to `cells` terminal cells, counting a character outside ASCII as two (wide letters
/// are; accents are counted too wide, which only leaves a little room).
pub fn fit_cells(s: &str, cells: usize) -> String {
    let width = |c: char| if c.is_ascii() { 1 } else { 2 };
    if s.chars().map(width).sum::<usize>() <= cells {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        if used + width(c) >= cells {
            break;
        }
        used += width(c);
        out.push(c);
    }
    out.push('…');
    out
}

/// Writes another computer's page and the files it named (`doc_page_files`) into a folder only
/// this account can read, keeping their relative places; the page's path there. Each name is
/// checked again here: the other computer chooses no place outside the folder.
pub fn page_copy(
    doc: &super::Id,
    answer: &serde_json::Value,
) -> anyhow::Result<std::path::PathBuf> {
    // A per-user runtime folder where there is one (another account can create names in /tmp).
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(std::env::temp_dir);
    page_copy_in(&base, doc, answer)
}

fn page_copy_in(
    base: &std::path::Path,
    doc: &super::Id,
    answer: &serde_json::Value,
) -> anyhow::Result<std::path::PathBuf> {
    use anyhow::Context;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let mine = base.join(format!("pctl-pages-{uid}"));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&mine)?;
    std::fs::set_permissions(&mine, std::fs::Permissions::from_mode(0o700))?;
    // The other computer names both: a document id is a UUID, a label has a letter or digit.
    let uuid = doc.name.len() == 36
        && doc.name.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        });
    let label = doc.machine.is_empty()
        || (doc.machine.bytes().any(|b| b.is_ascii_alphanumeric())
            && doc
                .machine
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)));
    anyhow::ensure!(uuid && label, "document id or computer label");
    let folder = mine.join(&doc.machine).join(&doc.name);
    let inside = folder.strip_prefix(&mine).is_ok_and(|rest| {
        rest.components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    });
    anyhow::ensure!(inside, "page copy outside its folder");
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&folder)?;
    let files = answer["files"].as_array().context("no page files")?;
    let first = files
        .first()
        .and_then(|f| f["path"].as_str())
        .unwrap_or_default();
    let html = first.rsplit_once('.').is_some_and(|(_, ext)| {
        ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm")
    });
    // What opens is a web page, never another type the other computer names (`.desktop` …).
    anyhow::ensure!(html, "not an HTML page");
    let mut page = None;
    for f in files {
        let name = f["path"].as_str().context("file name")?;
        anyhow::ensure!(
            crate::web::docs::plain_ref(name),
            "file name outside the page folder"
        );
        let body =
            super::term::unbase64(f["body"].as_str().context("file body")?).context("file body")?;
        let path = folder.join(name);
        if let Some(parent) = path.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        std::fs::write(&path, body)?;
        page.get_or_insert(path);
    }
    page.context("no page")
}

#[cfg(test)]
mod tests {
    /// Another computer's id or label never takes the copy out of its own folder (".." would
    /// delete above it), and only an HTML page is opened from it.
    #[test]
    fn a_page_copy_stays_in_its_folder_and_is_html() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("a").join("b");
        std::fs::create_dir_all(&base).unwrap();
        for canary in [root.path().join("a/keep"), base.join("keep")] {
            std::fs::write(&canary, "x").unwrap();
        }
        let page = |name: &str| serde_json::json!({"files": [{"path": name, "body": super::super::term::base64(b"<p>x</p>")}]});
        for (machine, id) in [
            ("host-a", ".."),
            (".", ".."),
            ("..", ".."),
            ("host-a", "."),
            ("host-a", "a/b"),
        ] {
            let doc = super::super::Id::new(machine, id);
            assert!(
                super::page_copy_in(&base, &doc, &page("page.html")).is_err(),
                "{machine} {id}"
            );
        }
        assert!(
            root.path().join("a/keep").exists() && base.join("keep").exists(),
            "nothing above the copies was deleted"
        );
        let doc = super::super::Id::new("host-a", "0b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0");
        assert!(
            super::page_copy_in(&base, &doc, &page("evil.desktop")).is_err(),
            "not an HTML page"
        );
        let copy = super::page_copy_in(&base, &doc, &page("Page.HTM")).unwrap();
        assert!(copy.starts_with(&base) && copy.ends_with("Page.HTM"));
    }

    use super::*;
    use serde_json::json;

    fn row(id: &str, new: bool, shown: u64) -> DocRow {
        DocRow {
            machine: String::new(),
            id: id.into(),
            project: "p".into(),
            title: id.into(),
            by: Some("p-main".into()),
            new,
            shown,
            open: None,
            open_seq: 0,
            native: true,
            kind: "document".into(),
            path: String::new(),
            versions: 1,
            size: 0,
            rev: String::new(),
            done: false,
            drawn_there: false,
        }
    }

    #[test]
    fn rows_come_from_the_list_answer() {
        let answer = json!({"docs": [
            {"id": "a", "project": "p", "title": "A", "by": "p-main", "new": true, "shown": 7},
            {"id": "b", "project": "p", "title": "B", "new": false},
            {"id": "broken"},
        ]});
        let rows = parse("m", &answer);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            (rows[0].machine.as_str(), rows[0].by.as_deref(), rows[0].new),
            ("m", Some("p-main"), true)
        );
        assert_eq!((rows[1].by.as_deref(), rows[1].new), (None, false));
        assert!(parse("m", &json!({})).is_empty());
    }

    #[test]
    fn titles_are_cut_to_the_cells_there_are() {
        assert_eq!(fit_cells("Plan", 10), "Plan");
        assert_eq!(fit_cells("abcdefghij", 6), "abcde…");
        // Four wide letters need eight cells; in six, two fit and the cut mark.
        assert_eq!(fit_cells("한글한글", 6), "한글…");
        assert_eq!(fit_cells("한글", 4), "한글");
    }

    #[test]
    fn only_a_document_that_became_new_is_announced() {
        let before = [row("a", true, 1), row("b", false, 1)];
        let now = [
            row("a", true, 1),
            row("b", true, 2),
            row("c", true, 3),
            row("d", false, 3),
        ];
        let ids: Vec<_> = arrivals(&before, &now, true)
            .iter()
            .map(|d| d.id.as_str())
            .collect();
        assert_eq!(ids, ["b", "c"], "a is unchanged, d is read");
        // Shown again while still unread: the person is told again.
        assert_eq!(
            arrivals(&[row("a", true, 1)], &[row("a", true, 5)], true).len(),
            1
        );
        assert!(
            arrivals(&before, &now, false).is_empty(),
            "first sight of a computer"
        );
    }
}
