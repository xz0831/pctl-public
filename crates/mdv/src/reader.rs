//! Reader state and source-independent selection; no terminal IO.
use crate::{Doc, Kind, Line, Style, ansi_lines, block_text};
use std::{
    collections::HashMap,
    fs, io,
    ops::Range,
    path::{Path, PathBuf},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Side {
    #[default]
    Off,
    Tree,
    Inbox,
    /// The host's own list (the app's documents of the project): rows given by `Reader::set_shown`.
    Shown,
}
impl Side {
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Tree,
            Self::Tree => Self::Inbox,
            Self::Inbox | Self::Shown => Self::Off,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Tree => "Tree",
            Self::Inbox => "Inbox",
            Self::Shown => "Shown",
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CopyMode {
    #[default]
    Text,
    Markdown,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position {
    pub block: usize,
    pub byte: usize,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub start: Position,
    pub end: Position,
}
impl Selection {
    pub fn ordered(self) -> (Position, Position) {
        if self.start <= self.end {
            (self.start, self.end)
        } else {
            (self.end, self.start)
        }
    }
}
#[derive(Default)]
pub struct State {
    pub side: Side,
    pub outline: bool,
    pub pinned: bool,
    pub updated: bool,
    pub focus: Option<usize>,
    pub copy_mode: CopyMode,
    pub selection: Option<Selection>,
    pub top: usize,
    pub tree_cursor: usize,
    pub tree_scroll: usize,
    pub shown_cursor: usize,
    pub shown_scroll: usize,
    pub inbox_cursor: usize,
    pub inbox_scroll: usize,
    pub outline_cursor: usize,
    pub side_focus: bool,
}
impl State {
    pub fn cycle(&mut self) {
        self.outline = false;
        self.side = self.side.next();
        self.side_focus = false;
    }
    pub fn outline(&mut self) {
        self.outline = !self.outline;
        self.side_focus = false;
    }
    pub fn new_doc(&mut self) {
        self.top = 0;
        self.focus = None;
        self.selection = None;
        self.copy_mode = CopyMode::Text;
        self.updated = false;
    }
    pub fn file_changed(&mut self) -> bool {
        self.updated = true;
        !self.pinned
    }
    pub fn toggle_copy(&mut self) {
        self.copy_mode = match self.copy_mode {
            CopyMode::Text => CopyMode::Markdown,
            CopyMode::Markdown => CopyMode::Text,
        };
    }
    pub fn move_focus(&mut self, doc: &Doc, forward: bool) {
        let ids: Vec<_> = doc
            .blocks
            .iter()
            .filter(|b| b.kind != Kind::Definition)
            .map(|b| b.id)
            .collect();
        if ids.is_empty() {
            self.focus = None;
            return;
        }
        let at = self.focus.and_then(|id| ids.iter().position(|x| *x == id));
        let next = match (at, forward) {
            (Some(i), true) => (i + 1).min(ids.len() - 1),
            (Some(i), false) => i.saturating_sub(1),
            (None, true) => 0,
            (None, false) => ids.len() - 1,
        };
        self.focus = Some(ids[next]);
    }
}
/// The most entries of a folder the side list keeps (the rest are counted: "… N more").
pub const TREE_MAX: usize = 2000;
/// The most names read from a folder before they are sorted: a bound on a huge folder.
const TREE_READ: usize = TREE_MAX * 10;
/// One entry of a folder of another computer, as its owner listed it: a name and a kind, nothing of
/// the contents. A link to a folder carries the folder it resolves to (the owner checked it).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RemoteEntry {
    pub name: String,
    pub dir: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}
/// What Enter on a row of the folder list did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeStep {
    /// Nothing to do (an empty list, the "more" row).
    None,
    /// The list now shows another folder.
    Into,
    /// A file: the host opens it.
    Open(PathBuf),
    /// A link to a folder outside this one: the resolved path is shown first, a second Enter follows it.
    Confirm(PathBuf),
}
/// The folder the side list shows: folders first, then files, by name; dotfiles hidden. Only names
/// and types are read, never the contents of a file. One implementation for the standalone viewer
/// and the reader cell of the app.
#[derive(Debug, Default)]
pub struct Tree {
    pub dir: PathBuf,
    pub entries: Vec<PathBuf>,
    /// How many entries past `TREE_MAX` are not listed.
    pub more: usize,
    /// A link that was asked to be followed once: Enter on it again goes.
    pending: Option<PathBuf>,
    /// The folder `up` came out of, to land the cursor on.
    left: Option<PathBuf>,
    /// A line shown instead of the entries (why this list cannot be shown: a folder of another computer).
    pub note: Option<String>,
    /// The folder is listed by its owner on another computer: the host fetches it (`take_want`) and
    /// hands the entries back (`set_listing`); nothing here touches this computer's files.
    remote: bool,
    /// What the owner said about each entry (remote lists only; same order as `entries`).
    kinds: Vec<RemoteEntry>,
    /// A folder to fetch, not yet fetched.
    want: Option<PathBuf>,
    /// Waiting for the owner's list.
    loading: bool,
}
impl Tree {
    pub fn at(dir: PathBuf) -> Self {
        Self {
            dir,
            ..Self::default()
        }
    }
    /// A folder of another computer: its entries come from `set_listing`.
    pub fn at_remote(dir: PathBuf) -> Self {
        Self {
            want: Some(dir.clone()),
            dir,
            remote: true,
            loading: true,
            ..Self::default()
        }
    }
    pub fn is_remote(&self) -> bool {
        self.remote
    }
    /// The folder the host should fetch now, once.
    pub fn take_want(&mut self) -> Option<PathBuf> {
        self.want.take()
    }
    /// Reissue a pending owner read when the host retires the previous navigation epoch.
    pub fn retry_pending(&mut self) {
        if self.remote && self.loading {
            self.want = Some(self.dir.clone());
        }
    }
    /// The owner's list of `dir`; ignored when the list has moved on to another folder.
    pub fn set_listing(&mut self, dir: &Path, found: Vec<RemoteEntry>, more: usize) {
        if !self.remote || dir != self.dir {
            return;
        }
        let found: Vec<_> = found.into_iter().take(TREE_MAX).collect();
        self.entries = found.iter().map(|e| dir.join(&e.name)).collect();
        self.kinds = found;
        self.more = more;
        self.note = None;
        self.loading = false;
        self.pending = None;
    }
    /// The owner could not list `dir`.
    pub fn listing_failed(&mut self, dir: &Path, why: &str) {
        if self.remote && dir == self.dir {
            self.entries.clear();
            self.kinds.clear();
            self.more = 0;
            self.loading = false;
            self.note = Some(why.to_string());
        }
    }
    fn go_remote(&mut self, dir: PathBuf) {
        self.dir = dir.clone();
        self.entries.clear();
        self.kinds.clear();
        self.more = 0;
        self.note = None;
        self.loading = true;
        self.want = Some(dir);
    }
    /// Read the folder again.
    pub fn list(&mut self) -> io::Result<()> {
        if self.remote {
            self.loading = true;
            self.want = Some(self.dir.clone());
            return Ok(());
        }
        let mut found: Vec<(bool, std::ffi::OsString, PathBuf)> = fs::read_dir(&self.dir)?
            .filter_map(Result::ok)
            .take(TREE_READ)
            .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
            .map(|e| {
                // A link counts as what it points to (no read of the target's contents).
                let dir = e.file_type().is_ok_and(|t| {
                    t.is_dir()
                        || (t.is_symlink() && fs::metadata(e.path()).is_ok_and(|m| m.is_dir()))
                });
                (dir, e.file_name(), e.path())
            })
            .collect();
        found.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        self.more = found.len().saturating_sub(TREE_MAX);
        found.truncate(TREE_MAX);
        self.entries = found.into_iter().map(|(_, _, p)| p).collect();
        self.pending = None;
        Ok(())
    }
    /// Row 0 is "../" (a double-click goes up, for a person with no keyboard at hand).
    fn has_up(&self) -> bool {
        self.note.is_none() && self.dir.parent().is_some()
    }
    /// The row a fresh list starts on: the first entry, not "../".
    pub fn first(&self) -> usize {
        usize::from(self.has_up() && !self.entries.is_empty())
    }
    /// "../", then one row per entry (folders with a trailing "/", a link to a folder with "↪"),
    /// and a last row that says how many are not listed.
    pub fn rows(&self) -> Vec<String> {
        if let Some(note) = &self.note {
            return vec![note.clone()];
        }
        let mut rows: Vec<String> = self
            .has_up()
            .then(|| "../".to_string())
            .into_iter()
            .chain(self.entries.iter().enumerate().map(|(i, p)| {
                if let Some(k) = self.kinds.get(i).filter(|_| self.remote) {
                    return format!(
                        "{}{}{}",
                        k.name,
                        if k.dir { "/" } else { "" },
                        if k.link.is_some() { " ↪" } else { "" }
                    );
                }
                let name = p.file_name().unwrap_or_default().to_string_lossy();
                let link = fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
                format!(
                    "{name}{}{}",
                    if p.is_dir() { "/" } else { "" },
                    if link && p.is_dir() { " ↪" } else { "" }
                )
            }))
            .collect();
        if self.loading && self.entries.is_empty() {
            rows.push("reading the folder…".into());
        }
        if self.more > 0 {
            rows.push(format!("… {} more", self.more));
        }
        rows
    }
    /// The row a list lands on after a move: the folder just left when it was `up`, else the first
    /// entry.
    pub fn landing(&mut self) -> usize {
        if self.loading {
            return self.first();
        }
        let at = self.left.take().and_then(|d| {
            self.entries
                .iter()
                .position(|p| *p == d)
                .map(|i| i + usize::from(self.has_up()))
        });
        at.unwrap_or_else(|| self.first())
    }
    /// How many rows `rows` gives.
    pub fn len(&self) -> usize {
        if self.note.is_some() {
            return 1;
        }
        usize::from(self.has_up())
            + self.entries.len()
            + usize::from(self.loading && self.entries.is_empty())
            + usize::from(self.more > 0)
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Enter on row `i`: into a folder, a file to open, or (for a link out of this folder) the
    /// resolved path to confirm.
    pub fn enter(&mut self, i: usize) -> io::Result<TreeStep> {
        if self.has_up() {
            let Some(i) = i.checked_sub(1) else {
                return Ok(if self.up()? {
                    TreeStep::Into
                } else {
                    TreeStep::None
                });
            };
            return self.enter_entry(i);
        }
        self.enter_entry(i)
    }
    fn enter_entry(&mut self, i: usize) -> io::Result<TreeStep> {
        let Some(p) = self.entries.get(i).cloned().filter(|_| self.note.is_none()) else {
            return Ok(TreeStep::None);
        };
        if self.remote {
            let Some(kind) = self.kinds.get(i).cloned() else {
                return Ok(TreeStep::None);
            };
            if !kind.dir {
                return Ok(TreeStep::Open(p));
            }
            let target = kind.link.map(PathBuf::from);
            if let Some(t) = &target
                && !t.starts_with(&self.dir)
                && self.pending.as_ref() != Some(t)
            {
                self.pending = Some(t.clone());
                return Ok(TreeStep::Confirm(t.clone()));
            }
            self.go_remote(target.unwrap_or(p));
            return Ok(TreeStep::Into);
        }
        if !p.is_dir() {
            return Ok(TreeStep::Open(p));
        }
        let link = fs::symlink_metadata(&p)?.file_type().is_symlink();
        let target = fs::canonicalize(&p)?;
        if link && !target.starts_with(&self.dir) && self.pending.as_ref() != Some(&target) {
            self.pending = Some(target.clone());
            return Ok(TreeStep::Confirm(target));
        }
        self.dir = if link { target } else { p };
        self.list()?;
        Ok(TreeStep::Into)
    }
    /// Go up one folder. Whether there was one.
    pub fn up(&mut self) -> io::Result<bool> {
        let Some(parent) = self.dir.parent().map(Path::to_path_buf) else {
            return Ok(false);
        };
        self.left = Some(std::mem::replace(&mut self.dir, parent));
        if self.remote {
            let dir = self.dir.clone();
            self.go_remote(dir);
            return Ok(true);
        }
        self.list()?;
        Ok(true)
    }
}
#[derive(Debug, Clone)]
pub struct Offer {
    pub id: String,
    pub path: String,
    pub agent: String,
    pub project: String,
    pub title: String,
    pub ts: u64,
    pub repeats: usize,
}
#[derive(Default)]
pub struct Inbox {
    pub entries: Vec<Offer>,
    pub arrivals: usize,
    initialized: bool,
    observed: HashMap<String, usize>,
}
impl Inbox {
    pub fn update(&mut self, offers: Vec<Offer>) {
        let mut by_id: HashMap<String, Offer> = HashMap::new();
        let mut counts: HashMap<String, usize> = HashMap::new();
        let mut latest = HashMap::new();
        for (sequence, offer) in offers.into_iter().enumerate() {
            *counts.entry(offer.id.clone()).or_default() += 1;
            latest.insert(offer.id.clone(), sequence);
            by_id.insert(offer.id.clone(), offer);
        }
        if self.initialized {
            self.arrivals += counts
                .iter()
                .map(|(id, n)| n.saturating_sub(*self.observed.get(id).unwrap_or(&0)))
                .sum::<usize>();
        }
        self.initialized = true;
        self.observed = counts;
        self.entries = by_id
            .into_values()
            .map(|mut offer| {
                offer.repeats = self.observed[&offer.id];
                offer
            })
            .collect();
        self.entries
            .sort_by_key(|o| std::cmp::Reverse(latest[&o.id]));
    }
}
#[derive(Debug, Clone)]
pub struct Row {
    pub line: Line,
    pub range: Range<usize>,
    pub discussion: bool,
    pub thread: Option<(usize, usize)>,
}
pub struct Layout {
    pub rows: Vec<Row>,
    pub texts: Vec<String>,
}
impl Layout {
    pub fn new(doc: &Doc, src: &str, width: usize, style: &Style) -> Self {
        let texts: Vec<_> = doc
            .blocks
            .iter()
            .map(|b| block_text(doc, b.id, style))
            .collect();
        let mut offsets = vec![0; doc.blocks.len()];
        // The common paragraph has a content row and a separator.
        let mut rows = Vec::with_capacity(doc.blocks.len().saturating_mul(2));
        ansi_lines(doc, src, width, style, |line| {
            let text = &texts[line.block_id];
            let from = offsets[line.block_id];
            let replacement = line.plain == "?"
                && text[from..]
                    .graphemes(true)
                    .next()
                    .is_some_and(|g| UnicodeWidthStr::width(g) > width);
            let start = if replacement || line.plain.is_empty() {
                from
            } else {
                text[from..].find(&line.plain).map_or(from, |n| from + n)
            };
            let end = if replacement {
                start + text[start..].graphemes(true).next().unwrap().len()
            } else {
                (start + line.plain.len()).min(text.len())
            };
            let (start, end) = line
                .source_offsets
                .as_ref()
                .map_or((start, end), |mapping| {
                    (
                        *mapping.first().unwrap_or(&start),
                        *mapping.iter().max().unwrap_or(&end),
                    )
                });
            let (start, end) = (start.min(text.len()), end.min(text.len()));
            offsets[line.block_id] = end;
            rows.push(Row {
                line,
                range: start..end,
                discussion: false,
                thread: None,
            });
        });
        Self { rows, texts }
    }
    pub fn point(&self, row: usize, cell: usize) -> Option<Position> {
        let row = self.rows.get(row)?;
        if row.discussion {
            return None;
        }
        let byte = cell_byte(&row.line.plain, cell);
        if let Some(offsets) = &row.line.source_offsets {
            return Some(Position {
                block: row.line.block_id,
                byte: offsets[byte].min(self.texts[row.line.block_id].len()),
            });
        }
        Some(Position {
            block: row.line.block_id,
            byte: if byte == row.line.plain.len() {
                row.range.end
            } else {
                (row.range.start + byte).min(row.range.end)
            },
        })
    }
    pub fn row_for(&self, pos: Position) -> usize {
        if let Some(index) = self.rows.iter().position(|r| {
            r.line.block_id == pos.block
                && r.line.source_offsets.as_ref().is_some_and(|mapping| {
                    mapping
                        .windows(2)
                        .any(|pair| pair[0] == pos.byte && pair[1] == pos.byte + 1)
                })
        }) {
            return index;
        }
        self.rows
            .iter()
            .position(|r| r.line.block_id == pos.block && r.range.end > pos.byte)
            .or_else(|| self.rows.iter().position(|r| r.line.block_id == pos.block))
            .unwrap_or(0)
    }
    pub fn anchor(&self, top: usize) -> Option<Position> {
        self.rows.get(top).map(|r| Position {
            block: r.line.block_id,
            byte: r
                .line
                .source_offsets
                .as_ref()
                .and_then(|mapping| {
                    r.line
                        .plain
                        .char_indices()
                        .find(|(_, c)| !c.is_whitespace() && !matches!(c, '|' | '-'))
                        .map(|(byte, _)| mapping[byte])
                })
                .unwrap_or(r.range.start),
        })
    }
    pub fn text_copy(&self, selection: Selection) -> String {
        let (a, b) = selection.ordered();
        (a.block..=b.block)
            .filter_map(|id| {
                let s = self.texts.get(id)?;
                let start = if id == a.block {
                    a.byte.min(s.len())
                } else {
                    0
                };
                let end = if id == b.block {
                    b.byte.min(s.len())
                } else {
                    s.len()
                };
                Some(s[start..end].to_owned())
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}
pub fn cell_byte(text: &str, cell: usize) -> usize {
    let mut cells = 0;
    for (i, g) in text.grapheme_indices(true) {
        let w = UnicodeWidthStr::width(g);
        if cells + w > cell {
            return i;
        }
        cells += w;
    }
    text.len()
}
pub fn markdown_copy(doc: &Doc, src: &str, selection: Selection) -> String {
    let (a, b) = selection.ordered();
    let last = if b.byte == 0 && b.block > a.block {
        b.block - 1
    } else {
        b.block
    };
    src[doc.blocks[a.block].range.start..doc.blocks[last].range.end].to_owned()
}
pub fn command_key(c: char, shift: bool) -> char {
    // Same two-set positions as yazi/gen_keymap.sh; search never calls this.
    let lower = "ㅂㅈㄷㄱㅅㅛㅕㅑㅐㅔㅁㄴㅇㄹㅎㅗㅓㅏㅣㅋㅌㅊㅍㅠㅜㅡ";
    let latin = "qwertyuiopasdfghjklzxcvbnm";
    let mapped = lower
        .chars()
        .position(|x| x == c)
        .and_then(|i| latin.chars().nth(i));
    let c = match c {
        'ㅃ' => 'Q',
        'ㅉ' => 'W',
        'ㄸ' => 'E',
        'ㄲ' => 'R',
        'ㅆ' => 'T',
        'ㅒ' => 'O',
        'ㅖ' => 'P',
        _ => mapped.unwrap_or(c),
    };
    if shift { c.to_ascii_uppercase() } else { c }
}
pub fn osc52(text: &str) -> String {
    const B: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::new();
    for chunk in text.as_bytes().chunks(3) {
        let n = ((chunk[0] as u32) << 16)
            | ((chunk.get(1).copied().unwrap_or(0) as u32) << 8)
            | chunk.get(2).copied().unwrap_or(0) as u32;
        for i in 0..4 {
            encoded.push(if i > chunk.len() {
                '='
            } else {
                B[((n >> (18 - 6 * i)) & 63) as usize] as char
            });
        }
    }
    format!("\x1b]52;c;{encoded}\x07")
}
#[cfg(test)]
mod tree_tests {
    use super::*;

    fn folder(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mdv-tree-{tag}-{}", crate::threads::new_id()));
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(dir).unwrap()
    }

    #[test]
    fn lists_folders_first_by_name_and_hides_dotfiles() {
        let d = folder("list");
        fs::create_dir(d.join("zeta")).unwrap();
        fs::create_dir(d.join("alpha")).unwrap();
        fs::create_dir(d.join(".git")).unwrap();
        fs::write(d.join("b.md"), "b").unwrap();
        fs::write(d.join("a.md"), "a").unwrap();
        fs::write(d.join(".env"), "x").unwrap();
        let mut t = Tree::at(d);
        t.list().unwrap();
        assert_eq!(t.rows(), ["../", "alpha/", "zeta/", "a.md", "b.md"]);
        assert_eq!(t.len(), 5);
        assert_eq!(t.first(), 1, "a fresh list starts on the first entry");
    }

    #[test]
    fn goes_into_a_folder_up_again_and_opens_a_file() {
        let d = folder("walk");
        fs::create_dir_all(d.join("sub/inner")).unwrap();
        fs::write(d.join("sub/note.md"), "n").unwrap();
        let mut t = Tree::at(d.clone());
        t.list().unwrap();
        assert!(matches!(t.enter(1).unwrap(), TreeStep::Into));
        assert_eq!(t.dir, d.join("sub"));
        assert_eq!(t.rows(), ["../", "inner/", "note.md"]);
        match t.enter(2).unwrap() {
            TreeStep::Open(p) => assert_eq!(p, d.join("sub/note.md")),
            _ => panic!("a file opens"),
        }
        // "../" is the row to double-click to go up.
        assert!(matches!(t.enter(0).unwrap(), TreeStep::Into));
        assert_eq!(t.dir, d);
        assert_eq!(t.landing(), 1, "up lands on the folder just left");
        assert_eq!(t.rows()[1..], ["sub/"]);
        assert!(t.up().unwrap());
        assert!(matches!(t.enter(100_000).unwrap(), TreeStep::None));
    }

    #[test]
    fn a_long_folder_stops_at_the_bound_and_says_how_many_more() {
        let d = folder("long");
        for i in 0..TREE_MAX + 7 {
            fs::write(d.join(format!("f{i:05}.md")), "").unwrap();
        }
        let mut t = Tree::at(d);
        t.list().unwrap();
        assert_eq!(t.entries.len(), TREE_MAX);
        assert_eq!(t.rows().last().unwrap(), "… 7 more");
        assert_eq!(t.len(), TREE_MAX + 2);
        // The last row is not an entry: Enter on it does nothing.
        assert!(matches!(t.enter(TREE_MAX + 1).unwrap(), TreeStep::None));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_folder_shows_where_it_goes_before_it_is_followed() {
        let d = folder("link");
        let out = folder("outside");
        fs::write(out.join("far.md"), "f").unwrap();
        std::os::unix::fs::symlink(&out, d.join("away")).unwrap();
        fs::create_dir(d.join("near")).unwrap();
        std::os::unix::fs::symlink(d.join("near"), d.join("shortcut")).unwrap();
        let mut t = Tree::at(d.clone());
        t.list().unwrap();
        assert_eq!(t.rows(), ["../", "away/ ↪", "near/", "shortcut/ ↪"]);
        match t.enter(1).unwrap() {
            TreeStep::Confirm(p) => assert_eq!(p, out),
            _ => panic!("a link out asks first"),
        }
        assert_eq!(t.dir, d, "not followed yet");
        assert!(matches!(t.enter(1).unwrap(), TreeStep::Into));
        assert_eq!(t.dir, out);
        // A link that stays inside the folder is followed at once.
        t.up().unwrap();
        let mut t = Tree::at(d.clone());
        t.list().unwrap();
        assert!(matches!(t.enter(3).unwrap(), TreeStep::Into));
        assert_eq!(t.dir, d.join("shortcut").canonicalize().unwrap());
    }

    #[test]
    fn a_note_replaces_the_list() {
        let d = folder("note");
        fs::write(d.join("a.md"), "").unwrap();
        let mut t = Tree::at(d);
        t.list().unwrap();
        t.note = Some("folders of mac are not listed yet".into());
        assert_eq!(t.rows(), ["folders of mac are not listed yet"]);
        assert!(matches!(t.enter(0).unwrap(), TreeStep::None));
    }

    #[test]
    fn a_folder_of_another_computer_is_asked_for_listed_by_its_owner_and_walked() {
        let entry = |name: &str, dir: bool, link: Option<&str>| RemoteEntry {
            name: name.into(),
            dir,
            link: link.map(String::from),
        };
        let mut t = Tree::at_remote(PathBuf::from("/srv/p/docs"));
        assert!(t.is_remote());
        assert_eq!(t.take_want(), Some(PathBuf::from("/srv/p/docs")));
        assert_eq!(t.take_want(), None, "asked for once");
        assert_eq!(t.rows(), ["../", "reading the folder…"]);
        let here = PathBuf::from("/srv/p/docs");
        t.set_listing(
            &here,
            vec![
                entry("sub", true, None),
                entry("out", true, Some("/srv/elsewhere")),
                entry("a.md", false, None),
            ],
            3,
        );
        assert_eq!(t.rows(), ["../", "sub/", "out/ ↪", "a.md", "… 3 more"]);
        // An answer for a folder the list has left is ignored.
        t.set_listing(Path::new("/srv/other"), vec![entry("x.md", false, None)], 0);
        assert_eq!(t.entries.len(), 3);
        // A file is for the host to open, a folder is asked for, a link out says where it goes first.
        assert_eq!(
            t.enter(3).unwrap(),
            TreeStep::Open(PathBuf::from("/srv/p/docs/a.md"))
        );
        assert_eq!(
            t.enter(2).unwrap(),
            TreeStep::Confirm(PathBuf::from("/srv/elsewhere"))
        );
        assert_eq!(
            t.take_want(),
            None,
            "a link out is not followed on the first Enter"
        );
        assert_eq!(t.enter(1).unwrap(), TreeStep::Into);
        assert_eq!(t.dir, PathBuf::from("/srv/p/docs/sub"));
        assert_eq!(t.take_want(), Some(PathBuf::from("/srv/p/docs/sub")));
        assert_eq!(t.rows(), ["../", "reading the folder…"]);
        t.set_listing(Path::new("/srv/p/docs/sub"), vec![], 0);
        assert_eq!(t.rows(), ["../"]);
        // Up asks for the parent and the cursor lands on the folder just left once it is listed.
        assert!(t.up().unwrap());
        assert_eq!(t.take_want(), Some(here.clone()));
        assert_eq!(t.landing(), t.first(), "not yet listed");
        t.set_listing(
            &here,
            vec![entry("sub", true, None), entry("a.md", false, None)],
            0,
        );
        assert_eq!(t.landing(), 1, "on sub/, after ../");
        // A folder that cannot be listed says why instead of rows.
        t.listing_failed(&here, "cannot list: a private place");
        assert_eq!(t.rows(), ["cannot list: a private place"]);
    }
}
