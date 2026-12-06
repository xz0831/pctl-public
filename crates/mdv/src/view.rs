use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
        MouseEventKind,
    },
    execute, queue,
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use mdv::{
    Doc, Kind, Style, mark, parse, parse_text,
    reader::{
        CopyMode, Inbox, Layout, Offer, Position, RemoteEntry, Selection, Side, State, Tree,
        TreeStep, cell_byte, command_key, markdown_copy, osc52,
    },
    visible,
};
use std::{
    collections::HashMap,
    env, fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub use mdv::threads::{AskHook, AskOutcome, AskRequest};

#[derive(Default)]
pub struct ViewOptions {
    pub project: Option<String>,
    pub look: Option<mdv::Look>,
    pub dark: bool,
}
#[derive(Debug, PartialEq, Eq)]
pub enum CopyOutcome {
    Copied,
    SentToTerminal,
    Failed(String),
}
pub struct Hooks {
    pub copy: Box<dyn FnMut(&str) -> CopyOutcome>,
    pub ask: Box<dyn FnMut(&AskRequest) -> AskOutcome + Send>,
}
impl Default for Hooks {
    fn default() -> Self {
        Self {
            copy: Box::new(|text| {
                match io::stdout()
                    .write_all(osc52(text).as_bytes())
                    .and_then(|_| io::stdout().flush())
                {
                    Ok(()) => CopyOutcome::SentToTerminal,
                    Err(e) => CopyOutcome::Failed(e.to_string()),
                }
            }),
            ask: Box::new(mdv::threads::default_ask),
        }
    }
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static SIGNAL: AtomicI32 = AtomicI32::new(0);
#[cfg(target_os = "macos")]
const SUSPEND: i32 = 18;
#[cfg(target_os = "macos")]
const STOP: i32 = 17;
#[cfg(not(target_os = "macos"))]
const SUSPEND: i32 = 20;
#[cfg(not(target_os = "macos"))]
const STOP: i32 = 19;
unsafe extern "C" {
    fn signal(sig: i32, handler: usize) -> usize;
    fn raise(sig: i32) -> i32;
}
extern "C" fn on_signal(sig: i32) {
    SIGNAL.store(sig, Ordering::SeqCst);
}
fn restore() {
    if ACTIVE.swap(false, Ordering::SeqCst) {
        let _ = terminal::disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            DisableMouseCapture,
            DisableBracketedPaste,
            Show,
            LeaveAlternateScreen
        );
        let _ = write!(
            io::stdout(),
            "{}\x1b]111\x07\x1b]110\x07",
            Style::default().reset
        );
        let _ = io::stdout().flush();
    }
}
fn activate(style: &Style) -> io::Result<()> {
    terminal::enable_raw_mode()?;
    ACTIVE.store(true, Ordering::SeqCst);
    execute!(
        io::stdout(),
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste,
        Hide
    )?;
    write!(
        io::stdout(),
        "\x1b]11;{}\x07\x1b]10;{}\x07",
        style.paper,
        style.ink
    )?;
    io::stdout().flush()
}
struct Terminal {
    handlers: Vec<(i32, usize)>,
}
impl Terminal {
    fn enter(style: &Style) -> io::Result<Self> {
        let mut guard = Self {
            handlers: Vec::new(),
        };
        for sig in [2, 15, SUSPEND] {
            // POSIX signal handler only sets an atomic; IO happens in the event loop.
            guard
                .handlers
                .push((sig, unsafe { signal(sig, on_signal as *const () as usize) }));
        }
        activate(style)?;
        Ok(guard)
    }
}
impl Drop for Terminal {
    fn drop(&mut self) {
        restore();
        for (sig, handler) in &self.handlers {
            unsafe {
                signal(*sig, *handler);
            }
        }
    }
}
fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let m = fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}
fn age(ts: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let n = now.saturating_sub(ts);
    if n < 60 {
        format!("{n}s")
    } else if n < 3600 {
        format!("{}m", n / 60)
    } else if n < 86400 {
        format!("{}h", n / 3600)
    } else {
        format!("{}d", n / 86400)
    }
}
// Feed timestamps accept Unix seconds or ISO 8601 with a numeric offset.
fn epoch(value: &serde_json::Value) -> Option<u64> {
    if let Some(n) = value.as_f64() {
        return (n.is_finite() && n >= 0.0 && n < u64::MAX as f64).then_some(n.floor() as u64);
    }
    let s = value.as_str()?;
    let date_time = s.get(..19)?;
    let (date, time) = date_time.split_once('T')?;
    let date = date
        .split('-')
        .map(str::parse::<i64>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let time = time
        .split(':')
        .map(str::parse::<i64>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let [year, month, day] = *date.as_slice() else {
        return None;
    };
    let [hour, minute, second] = *time.as_slice() else {
        return None;
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if !(1..=12).contains(&month)
        || !(1..=days[(month - 1) as usize]).contains(&day)
        || !(0..24).contains(&hour)
        || !(0..60).contains(&minute)
        || !(0..60).contains(&second)
    {
        return None;
    }
    let mut zone = s.get(19..)?;
    if let Some(fraction) = zone.strip_prefix('.') {
        let n = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if n == 0 {
            return None;
        }
        zone = &fraction[n..];
    }
    let offset = if zone == "Z" {
        0
    } else {
        let sign = match zone.as_bytes().first()? {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let digits = zone[1..].replace(':', "");
        if digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let h: i64 = digits[..2].parse().ok()?;
        let m: i64 = digits[2..].parse().ok()?;
        if h >= 24 || m >= 60 {
            return None;
        }
        sign * (h * 3600 + m * 60)
    };
    // Gregorian civil date to days since 1970-01-01.
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let days = era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468;
    u64::try_from(days * 86400 + hour * 3600 + minute * 60 + second - offset).ok()
}
fn read_feed(path: &Path) -> io::Result<Vec<Offer>> {
    let contents = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(contents
        .lines()
        .filter_map(|line| {
            let v: serde_json::Value = serde_json::from_str(line).ok()?;
            Some(Offer {
                id: v["id"].as_str()?.into(),
                path: v["path"].as_str()?.into(),
                agent: v["agent"].as_str().unwrap_or("unknown").into(),
                project: v["project"].as_str().unwrap_or_default().into(),
                title: v["title"].as_str().unwrap_or_default().into(),
                ts: epoch(&v["ts"]).unwrap_or(0),
                repeats: 1,
            })
        })
        .collect())
}
fn converter() -> PathBuf {
    env::var_os("MDV_CONVERTER")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            use std::os::unix::fs::PermissionsExt;
            let found = env::split_paths(&env::var_os("PATH").unwrap_or_default())
                .map(|p| p.join("unpress"))
                .find(|p| {
                    p.metadata()
                        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                });
            found.unwrap_or_else(|| PathBuf::from("docconv"))
        })
}
struct Conversion {
    child: Child,
    folder: PathBuf,
    anchor: Option<(u64, Position)>,
    fresh: bool,
}
impl Drop for Conversion {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}
/// Map physical source lines to rendered blocks; blank edits attach to the next block.
fn changed_blocks(src: &str, doc: &Doc, changes: &[mdv::lens::Change]) -> Vec<usize> {
    let mut starts = vec![0];
    starts.extend(
        src.match_indices('\n')
            .map(|(at, _)| at + 1)
            .filter(|at| *at < src.len()),
    );
    let mut blocks = Vec::new();
    for change in changes {
        let start = starts.get(change.new.start).copied().unwrap_or(src.len());
        let end = starts.get(change.new.end).copied().unwrap_or(src.len());
        let before = blocks.len();
        if !change.new.is_empty() {
            blocks.extend(
                doc.blocks
                    .iter()
                    .filter(|b| {
                        b.kind != Kind::Definition && b.range.start < end && b.range.end > start
                    })
                    .map(|b| b.id),
            );
        }
        if blocks.len() == before {
            // At EOF there is no following block; keep the deletion visible on the last one.
            if let Some(b) = doc
                .blocks
                .iter()
                .filter(|b| b.kind != Kind::Definition)
                .find(|b| b.range.end > start)
                .or_else(|| doc.blocks.iter().rev().find(|b| b.kind != Kind::Definition))
            {
                blocks.push(b.id);
            }
        }
    }
    blocks.sort_unstable();
    blocks.dedup();
    blocks
}
/// Source identity supplied by the owning application.
pub struct DocInfo {
    pub path: String,
    pub name: String,
    pub project: Option<String>,
    pub host: String,
    pub converted: bool,
}
// The embedding API passes captured events by value.
/// What the person did to an entry of the host's own list (`Reader::set_shown`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShownAct {
    Open,
    Done,
    Copy,
}
/// The side lists of an embedded reader: the host's own (`Shown`) and the folder list (`Files`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum List {
    Shown,
    Files,
}
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum Effect {
    /// An entry of the host's list: what to do and which row.
    Shown(ShownAct, usize),
    Copy(String),
    Ask(mdv::threads::Event),
    Retry(String),
    FocusAgent {
        project: String,
    },
    /// A file chosen in the folder list: the host opens it (in the same cell).
    Open(PathBuf),
    /// Return to the reading destination retained by the host.
    Return,
    /// Enter on a diagram block: the host opens its source, drawn, in the browser.
    Diagram(String),
}
/// Where a diagram's picture goes in the reader: the block, its rectangle (columns and rows from
/// the reader's top-left) and the picture rows scrolled above it.
#[derive(Debug, Clone, PartialEq)]
pub struct DiagramPlace {
    pub fingerprint: u64,
    pub x: u16,
    pub y: u16,
    pub cols: u16,
    pub rows: u16,
    pub skip: u16,
}
struct Sidebar {
    rows: Vec<String>,
    label: String,
    cursor: usize,
    scroll: usize,
    row_height: usize,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Menu {
    Block(usize),
    Controls(usize),
}
impl Menu {
    fn index(self) -> usize {
        match self {
            Self::Block(i) | Self::Controls(i) => i,
        }
    }
    fn select(self, i: usize) -> Self {
        match self {
            Self::Block(_) => Self::Block(i),
            Self::Controls(_) => Self::Controls(i),
        }
    }
}
/// Embeddable document state. All external work is returned as effects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BodyRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

pub struct Reader {
    external_body: bool,
    view_anchor: Option<(u64, Position, usize)>,
    parent: Tree,
    folder_epoch: u64,
    state: State,
    doc: Doc,
    src: String,
    layout: Layout,
    path: PathBuf,
    name: String,
    project: Option<String>,
    style: Style,
    size: (u16, u16),
    search: Option<String>,
    query: String,
    matches: Vec<Position>,
    match_at: usize,
    menu: Option<Menu>,
    composer: Option<(String, String, bool)>,
    threads: Vec<mdv::threads::Event>,
    message: String,
    read_failure: Option<String>,
    changes: Vec<mdv::lens::Change>,
    changed_blocks: Vec<usize>,
    converted: bool,
    content_available: bool,
    horizontal: usize,
    host: String,
    effects: Vec<Effect>,
    pending_ask: Option<String>,
    copy_link: bool,
    refresh_requested: bool,
    external_side: bool,
    markdown: bool,
    source_preview: bool,
    pending_text: Option<(String, Option<String>)>,
    /// The folder list of the side (`Side::Tree`), shared by the standalone viewer and the cell.
    tree: Tree,
    /// The host's own side list (rows it formats), the entry of the open document, and whether the
    /// host offers one at all.
    shown: Vec<String>,
    shown_current: Option<usize>,
    /// A stable name for each row, so the cursor stays on its entry when rows come and go.
    shown_keys: Vec<String>,
    shown_ready: bool,
    last_list: List,
    return_to: Option<String>,
    ask_unavailable: Option<String>,
    /// Diagram blocks, once the host draws them: block fingerprint → the rows its picture takes
    /// (a block without one shows its source). None: the host does not, and nothing changes.
    diagram_rows: Option<HashMap<u64, u16>>,
}
struct App {
    reader: Reader,
    copy_hook: Box<dyn FnMut(&str) -> CopyOutcome>,
    ask_hook: Arc<Mutex<AskHook>>,
    inbox: Inbox,
    feed: PathBuf,
    feed_stamp: Option<(SystemTime, u64)>,
    file_stamp: Option<(SystemTime, u64)>,
    thread_stamp: Option<(SystemTime, u64)>,
    pending_thread: Option<std::sync::mpsc::Receiver<Result<&'static str, String>>>,
    seen_store: Option<PathBuf>,
    lens_warning: Option<String>,
    conversion: Option<Conversion>,
}
impl std::ops::Deref for App {
    type Target = Reader;
    fn deref(&self) -> &Reader {
        &self.reader
    }
}
impl std::ops::DerefMut for App {
    fn deref_mut(&mut self) -> &mut Reader {
        &mut self.reader
    }
}
impl Reader {
    pub fn new(info: DocInfo, style: Style, width: u16, height: u16) -> Reader {
        let src = "";
        let doc = parse(src);
        let layout = Layout::new(&doc, src, width.saturating_sub(2).max(1) as usize, &style);
        Reader {
            state: State::default(),
            doc,
            src: src.into(),
            layout,
            path: PathBuf::from(info.path),
            name: info.name,
            project: info.project,
            style,
            size: (width, height),
            search: None,
            query: String::new(),
            matches: Vec::new(),
            match_at: 0,
            menu: None,
            composer: None,
            threads: vec![],
            message: String::new(),
            read_failure: None,
            converted: info.converted,
            content_available: false,
            horizontal: 0,
            changes: Vec::new(),
            changed_blocks: Vec::new(),
            host: info.host,
            effects: Vec::new(),
            pending_ask: None,
            copy_link: false,
            refresh_requested: false,
            external_side: false,
            shown: Vec::new(),
            shown_current: None,
            shown_keys: Vec::new(),
            shown_ready: false,
            last_list: List::Files,
            return_to: None,
            ask_unavailable: None,
            markdown: true,
            source_preview: false,
            pending_text: None,
            tree: Tree::default(),
            diagram_rows: None,
            external_body: false,
            view_anchor: None,
            parent: Tree::default(),
            folder_epoch: 0,
        }
    }
    fn next_change(&mut self) {
        let current = self
            .state
            .focus
            .or_else(|| self.layout.anchor(self.state.top).map(|p| p.block));
        if let Some(&block) = self
            .changed_blocks
            .iter()
            .find(|&&id| current.is_none_or(|at| id > at))
            .or_else(|| self.changed_blocks.first())
        {
            self.state.focus = Some(block);
            self.state.side_focus = false;
            self.state.top = self
                .layout
                .row_for(Position { block, byte: 0 })
                .min(self.max_top());
        }
    }
    fn side_visible(&self) -> bool {
        self.state.outline || self.external_side
    }
    fn overlay(&self) -> bool {
        self.side_visible() && self.size.0 < 80
    }
    fn side_width(&self) -> usize {
        if self.overlay() {
            self.size.0 as usize
        } else if self.browsing() {
            self.size.0 as usize * 3 / 7
        } else {
            (self.size.0 as usize / 4).clamp(24, 32)
        }
    }
    fn browsing(&self) -> bool {
        self.tree_on() && self.external_side
    }
    fn parent_width(&self) -> usize {
        if self.browsing() && !self.overlay() {
            (self.size.0 as usize / 7).max(1)
        } else {
            0
        }
    }
    fn doc_x(&self) -> usize {
        if self.browsing() && !self.overlay() {
            self.side_width() + 1
        } else {
            0
        }
    }
    fn width(&self) -> usize {
        (self.size.0 as usize)
            .saturating_sub(
                2 + if self.side_visible() && !self.overlay() {
                    self.side_width() + self.style.separator.len()
                } else {
                    0
                },
            )
            .max(1)
    }
    fn side_x(&self) -> usize {
        if self.browsing() {
            0
        } else {
            (self.size.0 as usize).saturating_sub(self.side_width())
        }
    }
    fn side_header_rows(&self) -> usize {
        if self.side_visible() { 2 } else { 0 }
    }
    fn height(&self) -> usize {
        self.size.1.saturating_sub(3).max(1) as usize
    }
    pub fn max_top(&self) -> usize {
        self.layout.rows.len().saturating_sub(self.height())
    }
    fn rewrap(&mut self) {
        let row = self.layout.rows.get(self.state.top).cloned();
        let anchor = self.reading_anchor();
        self.layout = Layout::new(&self.doc, &self.src, self.width(), &self.style);
        self.place_diagrams();
        self.insert_threads();
        if let Some(row) = row {
            let exact = self.layout.rows.iter().position(|r| {
                if row.discussion {
                    r.thread == row.thread
                } else {
                    !r.discussion
                        && r.line.block_id == row.line.block_id
                        && r.range == row.range
                        && r.line.plain == row.line.plain
                }
            });
            if let Some(top) = exact.or_else(|| anchor.map(|(_, p)| self.layout.row_for(p))) {
                self.state.top = top.min(self.max_top());
            }
        }
        self.view_anchor = anchor.map(|(hash, pos)| (hash, pos, self.state.top));
    }
    /// A diagram block gets a `diagram` row; once the host has its picture, the rows under it are
    /// blank rows the picture is placed on (the block's trailing blank row stays).
    fn place_diagrams(&mut self) {
        let Some(sizes) = &self.diagram_rows else {
            return;
        };
        if !self.doc.blocks.iter().any(|b| b.kind == Kind::Mermaid) {
            return;
        }
        let original = std::mem::take(&mut self.layout.rows);
        let mut rows = Vec::with_capacity(original.len() + self.doc.blocks.len());
        let mut i = 0;
        while i < original.len() {
            let id = original[i].line.block_id;
            let block = &self.doc.blocks[id];
            if block.kind != Kind::Mermaid || original[i].discussion {
                rows.push(original[i].clone());
                i += 1;
                continue;
            }
            let end = original[i..]
                .iter()
                .position(|r| r.line.block_id != id || r.discussion)
                .map_or(original.len(), |n| i + n);
            let row = |plain: &str| mdv::reader::Row {
                line: mdv::Line {
                    styled: plain.into(),
                    plain: plain.into(),
                    block_id: id,
                    horizontally_scrollable: false,
                    source_offsets: None,
                    inline: Vec::new(),
                },
                range: 0..0,
                discussion: false,
                thread: None,
            };
            match sizes.get(&block.fingerprint) {
                Some(&n) => {
                    rows.push(row("diagram"));
                    rows.extend((0..n).map(|_| row("")));
                    let body = original[i..end]
                        .iter()
                        .rposition(|r| !r.line.plain.is_empty())
                        .map_or(i, |n| i + n + 1);
                    rows.extend_from_slice(&original[body..end]);
                }
                None => {
                    rows.push(row("diagram · Enter opens it in the browser"));
                    rows.extend_from_slice(&original[i..end]);
                }
            }
            i = end;
        }
        self.layout.rows = rows;
    }
    fn insert_threads(&mut self) {
        if self.threads.is_empty() {
            return;
        }
        let mut rows = Vec::new();
        let original = std::mem::take(&mut self.layout.rows);
        let append = |rows: &mut Vec<mdv::reader::Row>,
                      e: &mdv::threads::Event,
                      event: usize,
                      block_id: usize,
                      changed: bool| {
            for (offset, mut line) in mdv::threads::lines(e, changed, self.width(), &self.style)
                .into_iter()
                .enumerate()
            {
                line.block_id = block_id;
                rows.push(mdv::reader::Row {
                    line,
                    range: 0..0,
                    discussion: true,
                    thread: Some((event, offset)),
                });
            }
        };
        for (i, row) in original.iter().enumerate() {
            rows.push(row.clone());
            if original
                .get(i + 1)
                .is_some_and(|next| next.line.block_id == row.line.block_id)
            {
                continue;
            }
            for (event, e) in self.threads.iter().enumerate().filter(|(_, e)| {
                e.path == self.path.to_string_lossy()
                    && mdv::threads::target(e, &self.doc) == Some(row.line.block_id)
            }) {
                append(&mut rows, e, event, row.line.block_id, false);
            }
        }
        // Detached history survives even if the entire current document is empty.
        for (event, e) in self.threads.iter().enumerate().filter(|(_, e)| {
            e.path == self.path.to_string_lossy() && mdv::threads::target(e, &self.doc).is_none()
        }) {
            append(
                &mut rows,
                e,
                event,
                self.doc.blocks.last().map_or(0, |b| b.id),
                true,
            );
        }
        self.layout.rows = rows;
    }
    fn show_text(&mut self, text: &str) {
        self.source_preview = false;
        self.content_available = false;
        self.src = text.into();
        self.doc = parse_text(text);
        self.layout = Layout::new(&self.doc, &self.src, self.width(), &self.style);
    }
    fn reading_anchor(&self) -> Option<(u64, Position)> {
        if let Some((hash, pos, top)) = self.view_anchor
            && top == self.state.top
            && self
                .doc
                .blocks
                .get(pos.block)
                .is_some_and(|b| b.fingerprint == hash)
        {
            return Some((hash, pos));
        }
        let pos = self.layout.anchor(self.state.top)?;
        Some((self.doc.blocks.get(pos.block)?.fingerprint, pos))
    }
    fn install(
        &mut self,
        mut src: String,
        markdown: bool,
        anchor: Option<(u64, Position)>,
        fresh: bool,
    ) {
        self.source_preview = src.len() > mdv::MAX_RENDER;
        if self.source_preview {
            let mut end = mdv::MAX_RENDER;
            while !src.is_char_boundary(end) {
                end -= 1;
            }
            src.truncate(end);
            src.shrink_to_fit();
        }
        self.content_available = true;
        self.src = src;
        self.doc = if markdown && !self.source_preview {
            parse(&self.src)
        } else {
            parse_text(&self.src)
        };
        self.layout = Layout::new(&self.doc, &self.src, self.width(), &self.style);
        self.place_diagrams();
        if fresh {
            self.state.new_doc();
            self.query.clear();
            self.matches.clear();
            self.horizontal = 0;
        } else {
            self.state.selection = None;
            self.state.updated = false;
            if let Some((hash, p)) = anchor {
                let id = self
                    .doc
                    .blocks
                    .iter()
                    .position(|b| b.fingerprint == hash)
                    .unwrap_or_else(|| p.block.min(self.doc.blocks.len().saturating_sub(1)));
                self.state.top = self
                    .layout
                    .row_for(Position {
                        block: id,
                        byte: p.byte,
                    })
                    .min(self.max_top());
                self.state.focus = Some(id).filter(|i| {
                    self.doc
                        .blocks
                        .get(*i)
                        .is_some_and(|b| b.kind != Kind::Definition)
                });
            }
            self.message = "Reloaded in place; selection cleared".into();
            self.find();
        }
    }
    fn find(&mut self) {
        self.matches.clear();
        if self.query.is_empty() {
            return;
        }
        for (id, text) in self.layout.texts.iter().enumerate() {
            for (byte, _) in text.match_indices(&self.query) {
                self.matches.push(Position { block: id, byte });
            }
        }
        self.match_at = 0;
    }
    fn jump_match(&mut self, forward: bool, first: bool) {
        if self.matches.is_empty() {
            self.message = "No matches".into();
            return;
        }
        if !first {
            self.match_at = if forward {
                (self.match_at + 1) % self.matches.len()
            } else {
                (self.match_at + self.matches.len() - 1) % self.matches.len()
            };
        }
        let pos = self.matches[self.match_at];
        self.state.top = self.layout.row_for(pos).min(self.max_top());
        self.state.focus = Some(pos.block);
        self.message = format!(
            "Search {}/{}: {}",
            self.match_at + 1,
            self.matches.len(),
            visible(&self.query)
        );
    }
    fn copy(&mut self, link: bool) -> io::Result<()> {
        if !link && !self.content_available {
            self.message = "No document text available".into();
            return Ok(());
        }
        let selection = self
            .state
            .selection
            .filter(|s| s.start != s.end)
            .or_else(|| {
                self.state.focus.and_then(|id| {
                    self.layout.texts.get(id).map(|text| Selection {
                        start: Position { block: id, byte: 0 },
                        end: Position {
                            block: id,
                            byte: text.len(),
                        },
                    })
                })
            });
        let text = if link {
            self.path.to_string_lossy().into_owned()
        } else if let Some(s) = selection {
            match self.state.copy_mode {
                CopyMode::Text => self.layout.text_copy(s),
                CopyMode::Markdown => markdown_copy(&self.doc, &self.src, s),
            }
        } else {
            self.message = "Focus a block with Tab or select text".into();
            return Ok(());
        };
        self.copy_link = link;
        self.effects.push(Effect::Copy(text));
        Ok(())
    }
    /// The inline runs' styles for these marks, joined.
    fn inline_ansi(&self, flags: u8) -> String {
        let mut out = String::new();
        for (flag, style) in [
            (mark::LINK, &self.style.link),
            (mark::STRONG, &self.style.strong),
            (mark::EMPH, &self.style.emphasis),
            (mark::STRIKE, &self.style.strike),
            (mark::CODE, &self.style.inline_code),
        ] {
            if flags & flag != 0 {
                out.push_str(style);
            }
        }
        out
    }
    /// The colours a block is drawn in: its kind's style (empty for body text).
    fn kind_ansi(&self, block: usize) -> &str {
        match self.doc.blocks.get(block).map(|b| &b.kind) {
            Some(Kind::Heading { .. }) => &self.style.heading,
            Some(Kind::Code { .. } | Kind::Mermaid | Kind::Math) => &self.style.code,
            Some(Kind::Quote) => &self.style.quote,
            Some(Kind::Table) => &self.style.table,
            _ => &self.style.body,
        }
    }
    fn headings(&self) -> Vec<usize> {
        self.doc
            .blocks
            .iter()
            .filter(|b| matches!(b.kind, Kind::Heading { .. }))
            .map(|b| b.id)
            .collect()
    }
    /// The folder list is the side list now (not the outline over it).
    fn tree_on(&self) -> bool {
        !self.state.outline && self.state.side == Side::Tree
    }
    /// The host's list is the side list now.
    fn shown_on(&self) -> bool {
        !self.state.outline && self.state.side == Side::Shown
    }
    fn side_cursor(&self) -> usize {
        if self.state.outline {
            self.state.outline_cursor
        } else if self.tree_on() {
            self.state.tree_cursor
        } else if self.shown_on() {
            self.state.shown_cursor
        } else {
            0
        }
    }
    fn set_side_cursor(&mut self, n: usize) {
        if self.state.outline {
            self.state.outline_cursor = n;
        } else if self.tree_on() {
            self.state.tree_cursor = n;
        } else if self.shown_on() {
            self.state.shown_cursor = n;
        }
    }
    fn side_scroll(&self) -> usize {
        if self.tree_on() {
            self.state.tree_scroll
        } else if self.shown_on() {
            self.state.shown_scroll
        } else {
            self.state.outline_cursor.saturating_sub(self.height() - 1)
        }
    }
    /// Keep the cursor of the list in the side inside what shows.
    fn normalize_tree_scroll(&mut self) {
        let height = self.height().saturating_sub(self.side_header_rows()).max(1);
        let (len, cursor, scroll) = if self.tree_on() {
            (
                self.tree.len(),
                &mut self.state.tree_cursor,
                &mut self.state.tree_scroll,
            )
        } else if self.shown_on() {
            (
                self.shown.len(),
                &mut self.state.shown_cursor,
                &mut self.state.shown_scroll,
            )
        } else {
            return;
        };
        *cursor = (*cursor).min(len.saturating_sub(1));
        if *cursor < *scroll {
            *scroll = *cursor;
        }
        if *cursor >= *scroll + height {
            *scroll = *cursor + 1 - height;
        }
    }
    /// Enter on the folder list's row: into a folder, or a file for the host to open. A link out of
    /// the folder says where it goes first.
    fn tree_activate(&mut self) -> io::Result<TreeStep> {
        let step = self.tree.enter(self.state.tree_cursor)?;
        match &step {
            TreeStep::Into => self.folder_changed(),
            TreeStep::Confirm(target) => {
                self.message = format!("Link to {}: Enter again to follow it", target.display());
            }
            _ => {}
        }
        Ok(step)
    }
    fn tree_up(&mut self) -> io::Result<()> {
        if self.tree.up()? {
            self.folder_changed();
        }
        Ok(())
    }
    fn folder_changed(&mut self) {
        self.folder_epoch += 1;
        self.sync_parent();
        self.parent.retry_pending();
        self.state.tree_cursor = self.tree.landing();
        self.state.tree_scroll = 0;
    }
    pub fn external_content(&mut self, on: bool) {
        self.external_body = on;
    }
    pub fn external_content_rect(&self) -> Option<BodyRect> {
        if !self.external_body || self.size.1 < 3 || self.popup_open() {
            return None;
        }
        Some(BodyRect {
            x: self.doc_x() as u16,
            y: 1,
            width: if self.overlay() {
                0
            } else {
                self.size
                    .0
                    .saturating_sub(self.doc_x() as u16)
                    .saturating_sub(if self.side_visible() && !self.browsing() {
                        (self.side_width() + self.style.separator.len()) as u16
                    } else {
                        0
                    })
            },
            height: self.size.1.saturating_sub(3),
        })
    }
    fn sync_parent(&mut self) {
        let dir = self
            .tree
            .dir
            .parent()
            .unwrap_or(&self.tree.dir)
            .to_path_buf();
        if self.parent.dir != dir {
            self.parent = if self.tree.is_remote() {
                Tree::at_remote(dir)
            } else {
                let mut t = Tree::at(dir);
                if let Err(e) = t.list() {
                    t.note = Some(e.to_string());
                }
                t
            };
        }
    }
    /// Show or hide the folder list. It starts at the folder of the open document.
    pub fn show_folders(&mut self, on: bool) {
        if on {
            if self.tree.dir.as_os_str().is_empty() {
                self.tree.dir = self
                    .path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_default();
            }
            if self.tree.entries.is_empty() && self.tree.note.is_none() {
                let _ = self.tree.list();
            }
            if self.state.side != Side::Tree {
                self.state.tree_cursor = self.tree.first();
                self.state.tree_scroll = 0;
            }
            self.last_list = List::Files;
            self.state.outline = false;
            self.state.side = Side::Tree;
            self.external_side = true;
            self.state.side_focus = true;
        } else {
            self.state.side = Side::Off;
            self.external_side = false;
            self.state.side_focus = false;
        }
        self.sync_parent();
        self.rewrap();
    }
    /// Show or hide the host's own list (`set_shown`), the cursor on the open document's entry.
    pub fn show_shown(&mut self, on: bool) {
        if !on {
            return self.show_folders(false);
        }
        if self.state.side != Side::Shown {
            self.state.shown_cursor = self.shown_current.unwrap_or(0);
            self.state.shown_scroll = 0;
        }
        self.last_list = List::Shown;
        self.state.outline = false;
        self.state.side = Side::Shown;
        self.external_side = true;
        self.state.side_focus = true;
        self.normalize_tree_scroll();
        self.rewrap();
    }
    /// The rows of the host's list, formatted by the host to `side_columns()`, and the row of the
    /// document the reader shows. Offering a list makes `T` and the header switch between it and the
    /// folders.
    pub fn set_shown(&mut self, rows: Vec<String>, keys: Vec<String>, current: Option<usize>) {
        if !self.shown_ready && self.side_list().is_none() {
            self.last_list = List::Shown;
        }
        // The cursor stays on its entry when rows come and go (a document shown meanwhile).
        if let Some(key) = self.shown_keys.get(self.state.shown_cursor)
            && let Some(at) = keys.iter().position(|k| k == key)
        {
            self.state.shown_cursor = at;
        }
        self.shown_keys = keys;
        self.shown = rows;
        self.shown_current = current;
        self.shown_ready = true;
        self.normalize_tree_scroll();
    }
    /// The row the host's list has the cursor on.
    pub fn shown_cursor(&self) -> usize {
        self.state.shown_cursor
    }
    /// Put the cursor of the host's list on the open document's entry.
    pub fn shown_to_current(&mut self) {
        if let Some(c) = self.shown_current {
            self.state.shown_cursor = c;
            self.state.shown_scroll = 0;
            self.normalize_tree_scroll();
        }
    }
    /// Where the folder list starts when the reader has no file of its own (a list-only cell).
    pub fn set_folder(&mut self, dir: PathBuf) {
        self.tree = if self.tree.is_remote() {
            Tree::at_remote(dir)
        } else {
            let mut t = Tree::at(dir);
            if let Err(e) = t.list() {
                t.note = Some(e.to_string());
            }
            t
        };
        self.folder_changed();
        self.rewrap();
    }
    pub fn folder_epoch(&self) -> u64 {
        self.folder_epoch
    }
    /// The side list covers the document (a narrow cell).
    pub fn overlaid(&self) -> bool {
        self.overlay()
    }
    /// Which list the side shows, if any.
    pub fn side_list(&self) -> Option<List> {
        if !self.external_side {
            None
        } else if self.tree_on() {
            Some(List::Files)
        } else if self.shown_on() {
            Some(List::Shown)
        } else {
            None
        }
    }
    /// `t`: put the side list away, or bring back the one that was last shown.
    fn toggle_list(&mut self) {
        if self.side_list().is_some() {
            self.show_folders(false);
        } else if self.shown_ready && self.last_list == List::Shown {
            self.show_shown(true);
        } else {
            self.show_folders(true);
        }
    }
    /// `T` or a click on the header: the other list.
    fn switch_list(&mut self, to: Option<List>) {
        let to = to.unwrap_or(match self.side_list().unwrap_or(self.last_list) {
            List::Shown => List::Files,
            List::Files => List::Shown,
        });
        match to {
            List::Shown => self.show_shown(true),
            List::Files => self.show_folders(true),
        }
    }
    /// A click on the header row: on `Shown` or `Files` of the side's title, that list. Whether it was.
    pub fn header_click(&mut self, x: u16, y: u16) -> bool {
        if y == 0 {
            let controls = self.controls();
            let start = (self.size.0 as usize).saturating_sub(controls.len());
            if self.browsing() && usize::from(x) < start.saturating_sub(1) {
                let path = self.tree.dir.to_string_lossy();
                let byte = cell_byte(&path, usize::from(x));
                let end = path
                    .get(byte..)
                    .and_then(|tail| tail.find('/').map(|i| byte + i))
                    .unwrap_or(path.len());
                let target = if end == 0 {
                    std::path::PathBuf::from("/")
                } else {
                    std::path::PathBuf::from(&path[..end])
                };
                if target != self.tree.dir {
                    self.set_folder(target);
                }
                return true;
            }
            let Some(at) = usize::from(x).checked_sub(start) else {
                return false;
            };
            for label in [
                "[Return]",
                "[Browse]",
                "[Close]",
                "[Copy]",
                "[Copy MD]",
                "[Ask]",
                "[Actions]",
            ] {
                if let Some(pos) = controls.find(label)
                    && (pos..pos + label.len()).contains(&at)
                {
                    self.activate_control(label);
                    return true;
                }
            }
            return false;
        }
        if self.menu.is_some() || y != 1 || !self.external_side || !self.in_side(x, y) {
            return false;
        }
        let start = 1
            + self.side_x()
            + if self.parent_width() > 0 {
                self.parent_width() + 1
            } else {
                0
            };
        let Some(at) = usize::from(x).checked_sub(start) else {
            return false;
        };
        match at {
            0..=6 if self.shown_ready => self.show_shown(true),
            0..=6 => self.show_folders(true),
            8..=14 if self.shown_ready => self.show_folders(true),
            8..=14 => {
                self.state.side = Side::Inbox;
                self.external_side = true;
                self.state.side_focus = true;
                self.rewrap();
            }
            16..=19 if self.tree_on() => {
                if let Err(e) = self.tree_up() {
                    self.message = e.to_string();
                }
            }
            _ => return false,
        }
        true
    }
    fn activate_control(&mut self, label: &str) {
        match label {
            "[Actions]" => {
                self.menu = if matches!(self.menu, Some(Menu::Controls(_))) {
                    None
                } else {
                    Some(Menu::Controls(0))
                }
            }
            "[Return]" => self.effects.push(Effect::Return),
            "[Browse]" => self.show_folders(true),
            "[Close]" => {
                self.state.outline = false;
                self.show_folders(false);
            }
            _ if self.typing() => {
                self.message = "Finish the current question or search first".into()
            }
            _ => {
                self.state.side_focus = false;
                if self.state.focus.is_none() {
                    self.state.focus = self.layout.anchor(self.state.top).map(|p| p.block);
                }
                if label.starts_with("[Copy") {
                    if let Err(e) = self.copy(false) {
                        self.message = e.to_string();
                    }
                } else if self.lacks_source_addresses() {
                    self.message = self
                        .ask_unavailable
                        .clone()
                        .unwrap_or_else(|| "Ask requires source-addressed text".into());
                } else if self.pending_ask.is_some() {
                    self.message = "Saving; please wait".into();
                } else {
                    self.composer = Some(("ask".into(), String::new(), false));
                }
            }
        }
    }
    fn controls(&self) -> String {
        let controls = self.control_labels().join(" ");
        if controls.len() > self.size.0 as usize {
            "[Actions]".into()
        } else {
            controls
        }
    }
    fn control_labels(&self) -> Vec<&'static str> {
        let mut labels = vec![];
        if self.return_to.is_some() {
            labels.push("[Return]");
        }
        labels.push(if self.side_visible() {
            "[Close]"
        } else {
            "[Browse]"
        });
        if self.external_body || self.overlay() {
            return labels;
        }
        labels.push(if self.state.copy_mode == CopyMode::Markdown {
            "[Copy MD]"
        } else {
            "[Copy]"
        });
        labels.push("[Ask]");
        labels
    }
    pub fn popup_open(&self) -> bool {
        self.menu.is_some()
    }
    pub fn set_return(&mut self, name: Option<String>) {
        self.return_to = name;
    }
    pub fn set_ask_unavailable(&mut self, reason: Option<&str>) {
        self.ask_unavailable = reason.map(String::from);
    }
    /// Move only navigation to another destination; its text, selection and draft remain its own.
    pub fn take_navigation(&mut self, from: &mut Self) {
        self.tree = std::mem::take(&mut from.tree);
        self.parent = std::mem::take(&mut from.parent);
        self.folder_epoch = from.folder_epoch;
        self.shown = std::mem::take(&mut from.shown);
        self.shown_keys = std::mem::take(&mut from.shown_keys);
        self.shown_current = from.shown_current;
        self.shown_ready = from.shown_ready;
        self.last_list = from.last_list;
        self.external_side = from.external_side;
        self.state.side = from.state.side;
        self.state.tree_cursor = from.state.tree_cursor;
        self.state.tree_scroll = from.state.tree_scroll;
        self.state.shown_cursor = from.state.shown_cursor;
        self.state.shown_scroll = from.state.shown_scroll;
        self.state.side_focus = from.state.side_focus;
        self.rewrap();
    }
    fn shown_keys(&self) -> bool {
        self.shown_on() && self.external_side && (self.state.side_focus || self.overlay())
    }
    fn shown_act(&mut self, act: ShownAct) {
        if self.shown.get(self.state.shown_cursor).is_some() {
            self.effects
                .push(Effect::Shown(act, self.state.shown_cursor));
        }
    }
    /// Say in the folder list why it has nothing to show (a document of another computer).
    pub fn folders_note(&mut self, note: Option<String>) {
        self.tree.note = note;
    }
    /// The folder list shows a folder of another computer, starting at `dir`: the host fetches each
    /// folder asked for (`take_folder_want`) and answers with `folder_listing`.
    pub fn remote_folder(&mut self, dir: PathBuf) {
        self.tree = Tree::at_remote(dir);
        self.folder_changed();
    }
    /// The folder of another computer the list is waiting for, once.
    pub fn take_folder_want(&mut self) -> Option<PathBuf> {
        self.tree.take_want().or_else(|| self.parent.take_want())
    }
    /// The owner's list of `dir` arrived.
    pub fn folder_listing(&mut self, dir: &Path, entries: Vec<RemoteEntry>, more: usize) {
        if dir == self.parent.dir && dir != self.tree.dir {
            self.parent.set_listing(dir, entries, more);
            return;
        }
        if dir != self.tree.dir {
            return;
        }
        self.tree.set_listing(dir, entries, more);
        self.state.tree_cursor = self.tree.landing();
        self.state.tree_scroll = 0;
    }
    /// The owner could not list `dir`: the list says why.
    pub fn folder_failed(&mut self, dir: &Path, why: &str) {
        if dir == self.parent.dir && dir != self.tree.dir {
            self.parent.listing_failed(dir, why);
        } else {
            self.tree.listing_failed(dir, why);
        }
    }
    /// The file the reader shows.
    pub fn source_path(&self) -> &Path {
        &self.path
    }
    pub fn source_info(&self) -> DocInfo {
        DocInfo {
            path: self.path.to_string_lossy().into_owned(),
            name: self.name.clone(),
            project: self.project.clone(),
            host: self.host.clone(),
            converted: self.converted,
        }
    }
    /// Show another file in this reader: its identity changes, the reading place starts again, the
    /// folder list and what the person has set stay.
    pub fn set_source(&mut self, info: DocInfo) {
        self.view_anchor = None;
        self.path = PathBuf::from(info.path);
        self.name = info.name;
        self.project = info.project;
        self.host = info.host;
        self.converted = info.converted;
        self.state.new_doc();
        self.message.clear();
        self.read_failure = None;
        self.threads.clear();
        self.search = None;
        self.composer = None;
        self.menu = None;
        self.pending_ask = None;
        self.pending_text = None;
        self.effects.clear();
        self.query.clear();
        self.matches.clear();
        self.changes.clear();
        self.changed_blocks.clear();
        self.state.pinned = false;
        self.show_text("");
        self.horizontal = 0;
    }
    pub fn navigation_keys(&self) -> bool {
        self.search.is_none()
            && (self.popup_open()
                || self.side_visible() && (self.state.side_focus || self.overlay()))
    }
    pub fn focus_body(&mut self) {
        self.state.side_focus = false;
    }
    pub fn folders_shown(&self) -> bool {
        self.tree_on() && self.external_side
    }
    /// The folder list's width in columns (the whole width when the cell is narrow: it covers the
    /// document then).
    pub fn side_columns(&self) -> usize {
        self.side_width()
    }
    /// Whether (x, y) of the reader is inside the side list's area (its rows or the blank under them).
    pub fn in_side(&self, x: u16, y: u16) -> bool {
        self.side_visible()
            && y > 0
            && usize::from(y) <= self.height()
            && (self.overlay()
                || if self.browsing() {
                    usize::from(x) < self.side_width()
                } else {
                    usize::from(x) >= self.side_x()
                })
    }
    /// The entry under (x, y): the whole width of its row counts, not just its name.
    pub fn side_hit(&self, x: u16, y: u16) -> Option<usize> {
        if self.browsing() && !self.overlay() && usize::from(x) <= self.parent_width() {
            return None;
        }
        let i = self.side_scroll() + usize::from(y).checked_sub(1 + self.side_header_rows())?;
        (self.in_side(x, y) && i < self.side_len()).then_some(i)
    }
    /// Select an entry of the side list without opening it.
    pub fn side_select(&mut self, i: usize) {
        self.state.side_focus = true;
        self.set_side_cursor(i.min(self.side_len().saturating_sub(1)));
        self.normalize_tree_scroll();
    }
    /// Open the selected entry (Enter, or a double-click).
    pub fn side_activate(&mut self) {
        if let Err(error) = self.side_enter() {
            self.message = visible(&error.to_string());
        }
        self.normalize_tree_scroll();
    }
    /// "Tree <folder>" with ~ for the home folder, cut from the left with "…" to fit the header.
    fn folder_label(&self) -> String {
        let dir = self.tree.dir.to_string_lossy();
        let home = env::var("HOME").unwrap_or_default();
        let shown = match dir.strip_prefix(home.as_str()) {
            Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => {
                format!("~{rest}")
            }
            _ => dir.into_owned(),
        };
        let prefix = if self.shown_ready {
            "Shown [Files]"
        } else {
            "Tree"
        };
        let room = self.side_width().saturating_sub(self.parent_width() + 2);
        let width = UnicodeWidthStr::width(shown.as_str());
        if width <= room {
            return format!("{prefix} {shown}");
        }
        let tail: String = shown
            .chars()
            .rev()
            .scan(0, |w, c| {
                *w += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                (*w < room).then_some(c)
            })
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("{prefix} …{tail}")
    }
    /// The folder the list shows, and a note when part of it is not listed.
    pub fn folder(&self) -> &Path {
        &self.tree.dir
    }
    /// Set the message line (the host's own words, e.g. why a file did not open).
    pub fn say(&mut self, text: &str) {
        self.message = visible(text);
    }
    pub fn load_failed(&mut self, why: &str) {
        if !self.content_available {
            // Diagnostics wrap as prose; paths and punctuation remain literal.
            let mut text = String::new();
            for c in format!("Cannot open {}\n\n{}", self.name, why).chars() {
                if c.is_ascii_punctuation() {
                    text.push('\\');
                }
                text.push(c);
            }
            self.src = text;
            self.doc = parse(&self.src);
            self.rewrap();
        }
        self.say(why);
        self.read_failure = Some(self.message.clone());
    }
    /// Clear a recovered read failure only while it still owns the message line.
    pub fn load_succeeded(&mut self) -> bool {
        let clear = self
            .read_failure
            .take()
            .is_some_and(|why| self.message == why);
        if clear {
            self.message.clear();
        }
        clear
    }
    fn handle_key(&mut self, key: KeyEvent) -> io::Result<bool> {
        if key.kind == KeyEventKind::Release {
            return Ok(false);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Ok(true);
        }
        if let Some(Menu::Controls(at)) = self.menu {
            let labels = self.control_labels();
            match key.code {
                KeyCode::Esc => self.menu = None,
                KeyCode::Up => self.menu = Some(Menu::Controls(at.saturating_sub(1))),
                KeyCode::Down => self.menu = Some(Menu::Controls((at + 1).min(labels.len() - 1))),
                KeyCode::Enter => {
                    self.menu = None;
                    self.activate_control(labels[at]);
                }
                _ => {}
            }
            return Ok(false);
        }
        if self.side_visible()
            && self.state.side_focus
            && self.search.is_none()
            && (self.composer.is_some() || self.overlay())
        {
            match key.code {
                KeyCode::Esc => self.show_folders(false),
                KeyCode::Down | KeyCode::Char('j') => self
                    .side_select((self.side_cursor() + 1).min(self.side_len().saturating_sub(1))),
                KeyCode::Up | KeyCode::Char('k') => {
                    self.side_select(self.side_cursor().saturating_sub(1))
                }
                KeyCode::Home | KeyCode::Char('g') => self.side_select(0),
                KeyCode::End | KeyCode::Char('G') => {
                    self.side_select(self.side_len().saturating_sub(1))
                }
                KeyCode::PageDown | KeyCode::Char(' ') => self.side_select(
                    (self.side_cursor() + self.height()).min(self.side_len().saturating_sub(1)),
                ),
                KeyCode::PageUp => {
                    self.side_select(self.side_cursor().saturating_sub(self.height()))
                }
                KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                    self.side_enter()?;
                }
                KeyCode::Backspace | KeyCode::Left | KeyCode::Char('h') => {
                    self.tree_up()?;
                }
                KeyCode::Char('T') if self.shown_ready => self.switch_list(None),
                KeyCode::Char('d' | 'D') if self.shown_on() => self.shown_act(ShownAct::Done),
                KeyCode::Char('y' | 'Y') if self.shown_on() => self.shown_act(ShownAct::Copy),
                KeyCode::Char('f' | 'F') => self.state.side_focus = false,
                KeyCode::Char('t' | 'T') => self.show_folders(false),
                _ => {}
            }
            return Ok(false);
        }
        if self.external_body
            && self.menu.is_none()
            && !matches!(
                key.code,
                KeyCode::Char(
                    't' | 'T' | 'q' | 'j' | 'k' | 'h' | 'l' | 'g' | 'G' | 'f' | 'F' | ' '
                ) | KeyCode::Esc
                    | KeyCode::Enter
                    | KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Backspace
                    | KeyCode::Home
                    | KeyCode::End
                    | KeyCode::PageUp
                    | KeyCode::PageDown
            )
            && !(self.shown_on() && matches!(key.code, KeyCode::Char('d' | 'D' | 'y' | 'Y')))
        {
            return Ok(false);
        }
        if let Some((kind, mut text, mut cancel)) = self.composer.take() {
            match key.code {
                KeyCode::Esc if text.is_empty() || cancel => return Ok(false),
                KeyCode::Esc => {
                    cancel = true;
                    self.message = "Escape again to discard draft; any other key keeps it".into();
                }
                KeyCode::Enter if !text.trim().is_empty() => {
                    self.send_thread(kind, text)?;
                    return Ok(false);
                }
                KeyCode::Backspace => {
                    text.pop();
                    cancel = false;
                }
                KeyCode::Char(c)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && text.chars().count() < 2000 =>
                {
                    text.push(c);
                    cancel = false;
                }
                _ => {
                    cancel = false;
                }
            }
            self.composer = Some((kind, text, cancel));
            return Ok(false);
        }
        if self.search.is_some() {
            match key.code {
                KeyCode::Esc => self.search = None,
                KeyCode::Enter => {
                    self.query = self.search.take().unwrap_or_default();
                    self.find();
                    self.jump_match(true, true);
                }
                KeyCode::Backspace => {
                    if let Some(s) = self.search.as_mut()
                        && let Some((i, _)) = s.grapheme_indices(true).next_back()
                    {
                        s.truncate(i);
                    }
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.search.as_mut().unwrap().push(c);
                }
                _ => {}
            }
            return Ok(false);
        }
        let code = match key.code {
            KeyCode::Char(c) => {
                KeyCode::Char(command_key(c, key.modifiers.contains(KeyModifiers::SHIFT)))
            }
            other => other,
        };
        if let Some(Menu::Block(at)) = self.menu {
            match code {
                KeyCode::Esc => self.menu = None,
                KeyCode::Up | KeyCode::Char('k') => {
                    self.menu = Some(Menu::Block(at.saturating_sub(1)))
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.menu = Some(Menu::Block((at + 1).min(6)))
                }
                KeyCode::Char('a' | 'A') => self.focus_agent(),
                KeyCode::Char('s' | 'S') => self.retry_question()?,
                KeyCode::Char('m') | KeyCode::Char(' ') => self.state.toggle_copy(),
                KeyCode::Enter => match at {
                    5 => self.focus_agent(),
                    6 => self.retry_question()?,
                    0 => {
                        self.copy(false)?;
                        self.menu = None;
                    }
                    1 => self.state.toggle_copy(),
                    2 => {
                        self.copy(true)?;
                        self.menu = None;
                    }
                    _ => {
                        self.menu = None;
                        if self.pending_ask.is_some() {
                            self.message = "Saving; please wait".into();
                        // shortcut: converted blocks lack original byte maps, enable when docconv supplies ranges.
                        } else if self.lacks_source_addresses() {
                            self.message = self.ask_unavailable.clone().unwrap_or_else(|| {
                                "Ask/Comment requires source-addressed text".into()
                            });
                        } else {
                            self.composer = Some((
                                if at == 3 { "comment" } else { "ask" }.into(),
                                String::new(),
                                false,
                            ));
                            self.menu = None;
                        }
                    }
                },
                _ => {}
            }
            return Ok(false);
        }
        match code {
            KeyCode::Char('d' | 'D') if self.shown_keys() => self.shown_act(ShownAct::Done),
            KeyCode::Char('y' | 'Y') if self.shown_keys() => self.shown_act(ShownAct::Copy),
            KeyCode::Char('d' | 'D') => self.next_change(),
            KeyCode::Char('a' | 'A') => self.focus_agent(),
            KeyCode::Char('s' | 'S') => self.retry_question()?,
            KeyCode::Char('q') => return Ok(true),
            KeyCode::Char('o' | 'O') => {
                self.state.outline();
                self.rewrap();
            }
            KeyCode::Char('T') if self.shown_ready => self.switch_list(None),
            KeyCode::Char('t' | 'T') => self.toggle_list(),
            KeyCode::Esc => {
                if self.side_list().is_some() {
                    self.show_folders(false);
                } else if self.side_visible() {
                    self.state.outline = false;
                    self.state.side_focus = false;
                    self.rewrap();
                } else {
                    self.state.selection = None;
                }
            }
            KeyCode::Char('p' | 'P') => {
                self.state.pinned = !self.state.pinned;
                self.message = if self.state.pinned {
                    "Pinned".into()
                } else {
                    "Unpinned".into()
                };
                if !self.state.pinned && self.state.updated {
                    self.refresh();
                }
            }
            KeyCode::Char('r' | 'R') => {
                self.refresh();
            }
            KeyCode::Char('m' | 'M') => self.state.toggle_copy(),
            KeyCode::Char('y' | 'Y') => self.copy(false)?,
            KeyCode::Char('/') => self.search = Some(String::new()),
            KeyCode::Char('n') => self.jump_match(true, false),
            KeyCode::Char('N') => self.jump_match(false, false),
            KeyCode::Tab | KeyCode::BackTab if self.content_available => {
                self.state.side_focus = false;
                self.state.move_focus(&self.doc, code == KeyCode::Tab);
                if let Some(id) = self.state.focus {
                    let row = self.layout.row_for(Position { block: id, byte: 0 });
                    if row < self.state.top || row >= self.state.top + self.height() {
                        self.state.top = row.min(self.max_top());
                    }
                }
            }
            KeyCode::Char('f' | 'F') if self.side_visible() => {
                self.state.side_focus = !self.state.side_focus
            }
            _ => {
                if self.side_visible() && (self.state.side_focus || self.overlay()) {
                    let cursor = self.side_cursor();
                    let last = self.side_len().saturating_sub(1);
                    match code {
                        KeyCode::Down | KeyCode::Char('j') => {
                            self.set_side_cursor((cursor + 1).min(last))
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            self.set_side_cursor(cursor.saturating_sub(1))
                        }
                        KeyCode::PageDown | KeyCode::Char(' ') => {
                            self.set_side_cursor((cursor + self.height()).min(last))
                        }
                        KeyCode::PageUp => {
                            self.set_side_cursor(cursor.saturating_sub(self.height()))
                        }
                        KeyCode::Char('g') | KeyCode::Home => self.set_side_cursor(0),
                        KeyCode::Char('G') | KeyCode::End => self.set_side_cursor(last),
                        KeyCode::Enter => self.side_enter()?,
                        KeyCode::Backspace | KeyCode::Char('h') if self.tree_on() => {
                            self.tree_up()?
                        }
                        _ => {}
                    }
                    self.normalize_tree_scroll();
                } else {
                    match code {
                        KeyCode::Down | KeyCode::Char('j') => {
                            self.state.top = (self.state.top + 1).min(self.max_top())
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            self.state.top = self.state.top.saturating_sub(1)
                        }
                        KeyCode::PageDown | KeyCode::Char(' ') => {
                            self.state.top = (self.state.top + self.height()).min(self.max_top())
                        }
                        KeyCode::PageUp => {
                            self.state.top = self.state.top.saturating_sub(self.height())
                        }
                        KeyCode::Char('g') => self.state.top = 0,
                        KeyCode::Char('G') => self.state.top = self.max_top(),
                        KeyCode::Right => self.horizontal += 8,
                        KeyCode::Left => self.horizontal = self.horizontal.saturating_sub(8),
                        KeyCode::Enter if self.content_available && self.state.focus.is_some() => {
                            let diagram = self.diagram_rows.as_ref().and_then(|_| {
                                mdv::diagram_source(
                                    &self.src,
                                    self.doc.blocks.get(self.state.focus?)?,
                                )
                            });
                            match diagram {
                                Some(source) => self.effects.push(Effect::Diagram(source)),
                                None => self.menu = Some(Menu::Block(0)),
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(false)
    }
    fn handle_mouse(&mut self, mouse: MouseEvent) -> io::Result<()> {
        if mouse.kind == MouseEventKind::Down(MouseButton::Left)
            && self.header_click(mouse.column, mouse.row)
        {
            return Ok(());
        }
        if self.composer.is_some() && !matches!(self.menu, Some(Menu::Controls(_))) {
            return Ok(());
        }
        let x = mouse.column as usize;
        let y = mouse.row as usize;
        if y == 0 || y > self.height() {
            return Ok(());
        }
        if let Some(menu) = self.menu {
            let x0 = self.doc_x().min(self.size.0.saturating_sub(1) as usize);
            let height = (self.menu_labels().len() + 2).min(self.height());
            match mouse.kind {
                MouseEventKind::ScrollDown => {
                    self.menu =
                        Some(menu.select((menu.index() + 1).min(self.menu_labels().len() - 1)));
                }
                MouseEventKind::ScrollUp => {
                    self.menu = Some(menu.select(menu.index().saturating_sub(1)));
                }
                MouseEventKind::Down(MouseButton::Left)
                    if x > x0 && x + 1 < x0 + self.menu_width() && y >= 2 && y < height =>
                {
                    self.menu = Some(menu.select(self.menu_top() + y - 2));
                    self.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))?;
                }
                _ => {}
            }
            return Ok(());
        }
        if self.in_side(mouse.column, mouse.row) {
            let Some(i) = self.side_hit(mouse.column, mouse.row) else {
                return Ok(());
            };
            match mouse.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    self.state.side_focus = true;
                    self.set_side_cursor(i.min(self.side_len().saturating_sub(1)));
                    self.side_enter()?;
                }
                MouseEventKind::ScrollDown => self.set_side_cursor(
                    (self.side_cursor() + 3).min(self.side_len().saturating_sub(1)),
                ),
                MouseEventKind::ScrollUp => {
                    self.set_side_cursor(self.side_cursor().saturating_sub(3))
                }
                _ => {}
            }
            return Ok(());
        }
        let row = self.state.top + y - 1;
        match mouse.kind {
            MouseEventKind::ScrollDown => self.state.top = (self.state.top + 3).min(self.max_top()),
            MouseEventKind::ScrollUp => self.state.top = self.state.top.saturating_sub(3),
            MouseEventKind::Down(MouseButton::Left) => {
                self.state.side_focus = false;
                if let Some(r) = self.layout.rows.get(row).filter(|r| !r.discussion) {
                    self.state.focus = Some(r.line.block_id);
                }
                if x < self.doc_x() + 2 {
                    self.state.selection = None;
                } else if let Some(p) = self.mouse_point(row, x) {
                    self.state.selection = Some(Selection { start: p, end: p });
                }
            }
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left) => {
                if let Some(p) = self.mouse_point(row, x)
                    && let Some(s) = self.state.selection.as_mut()
                {
                    s.end = p;
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn mouse_point(&self, row: usize, x: usize) -> Option<Position> {
        let r = self.layout.rows.get(row)?;
        self.layout.point(
            row,
            x.saturating_sub(self.doc_x() + 2)
                + if r.line.horizontally_scrollable {
                    self.horizontal
                } else {
                    0
                },
        )
    }
    fn menu_top(&self) -> usize {
        self.menu.map_or(0, |menu| {
            menu.index().saturating_sub(self.height().saturating_sub(3))
        })
    }
    fn menu_labels(&self) -> Vec<String> {
        if matches!(self.menu, Some(Menu::Controls(_))) {
            return self
                .control_labels()
                .into_iter()
                .map(|s| s.trim_matches(['[', ']']).into())
                .collect();
        }
        vec![
            "Copy".to_owned(),
            format!(
                "{}Markdown source",
                if self.state.copy_mode == CopyMode::Markdown {
                    &self.style.checked
                } else {
                    &self.style.unchecked
                }
            ),
            "Link".into(),
            "Comment".into(),
            "Ask the agent".into(),
            "a Go to agent".into(),
            "s Retry blocked question".into(),
        ]
    }
    fn menu_width(&self) -> usize {
        let labels = self.menu_labels();
        if matches!(self.menu, Some(Menu::Controls(_))) {
            return (labels.iter().map(|s| s.len()).max().unwrap_or(0) + 3)
                .min(self.size.0 as usize);
        }
        let x = self.doc_x().min(self.size.0.saturating_sub(1) as usize);
        let gutter = UnicodeWidthStr::width(self.style.focus_gutter.as_str())
            .max(UnicodeWidthStr::width(self.style.idle_gutter.as_str()));
        (labels
            .iter()
            .map(|s| UnicodeWidthStr::width(s.as_str()))
            .max()
            .unwrap_or(0)
            + gutter
            + 4)
        .min((self.size.0 as usize).saturating_sub(x))
    }
    fn lacks_source_addresses(&self) -> bool {
        self.converted
            || self.source_preview
            || !self.content_available
            || self.ask_unavailable.is_some()
    }
    fn send_thread(&mut self, kind: String, text: String) -> io::Result<()> {
        if self.lacks_source_addresses() {
            return Ok(());
        }
        if self.pending_text.is_some() {
            self.message = "Original passage moved or changed; refresh before sending".into();
            self.composer = Some((kind, text, false));
            return Ok(());
        }
        let Some(block) = self.state.focus.and_then(|i| self.doc.blocks.get(i)) else {
            return Ok(());
        };
        let current = &self.src;
        let path = self.path.to_string_lossy().into_owned();
        let mut event = mdv::threads::Event {
            recipient: None,
            kind,
            req_id: format!("{:032x}", next_request_id()),
            project: Some(self.project()),
            feed_id: None,
            path,
            block_id: block.id,
            range: [block.range.start, block.range.end],
            fingerprint: format!("{:016x}", block.fingerprint),
            text,
            source: "terminal".into(),
            time: 0,
            agent: None,
            quote: None,
            before: None,
            after: None,
            doc_hash: None,
            selected: None,
        };
        if let Some(selection) = self.state.selection {
            let (a, b) = selection.ordered();
            if a.block <= block.id && b.block >= block.id && a != b {
                let within = Selection {
                    start: Position {
                        block: block.id,
                        byte: if a.block == block.id { a.byte } else { 0 },
                    },
                    end: Position {
                        block: block.id,
                        byte: if b.block == block.id {
                            b.byte
                        } else {
                            self.layout.texts[block.id].len()
                        },
                    },
                };
                event.selected = Some(self.layout.text_copy(within));
            }
        }
        mdv::threads::capture(&mut event, current, &self.doc).map_err(io::Error::other)?;
        self.pending_ask = Some(event.req_id.clone());
        self.effects.push(Effect::Ask(event));
        self.message = "Saving".into();
        Ok(())
    }
    fn project(&self) -> String {
        self.project.clone().unwrap_or_default()
    }
    fn focus_agent(&mut self) {
        self.effects.push(Effect::FocusAgent {
            project: self.project(),
        });
        self.menu = None;
    }
    fn retry_question(&mut self) -> io::Result<()> {
        self.menu = None;
        if self.source_preview {
            return Ok(());
        }
        if self.pending_ask.is_some() {
            return Ok(());
        }
        let events = &self.threads;
        let event = events
            .iter()
            .rev()
            .find(|e| {
                e.kind == "ask"
                    && Path::new(&e.path) == self.path
                    && mdv::threads::target(e, &self.doc) == self.state.focus
                    && mdv::threads::retryable(events, &e.req_id)
            })
            .cloned();
        if let Some(event) = event {
            self.pending_ask = Some(event.req_id.clone());
            self.effects.push(Effect::Retry(event.req_id));
            self.message = "Retrying saved question".into();
        } else {
            self.message = "No saved question to retry in this block".into();
        }
        Ok(())
    }
    pub fn copy_done(&mut self, outcome: CopyOutcome) {
        self.message = match outcome {
            CopyOutcome::Copied => "Copied".into(),
            CopyOutcome::Failed(reason) => format!("Copy failed: {reason}"),
            CopyOutcome::SentToTerminal => {
                if self.copy_link {
                    "Link sent via OSC 52 (paste to verify)".into()
                } else if self.state.copy_mode == CopyMode::Markdown
                    && self.state.selection.is_some()
                {
                    "Containing block's Markdown sent via OSC 52 (paste to verify)".into()
                } else {
                    "Copy sent via OSC 52 (paste to verify)".into()
                }
            }
        };
    }
    fn side_len(&self) -> usize {
        if self.tree_on() {
            self.tree.len()
        } else if self.shown_on() {
            self.shown.len()
        } else {
            self.headings().len()
        }
    }
    fn side_enter(&mut self) -> io::Result<()> {
        if self.shown_on() {
            self.shown_act(ShownAct::Open);
            return Ok(());
        }
        if self.tree_on() {
            match self.tree_activate()? {
                TreeStep::Open(path) => {
                    self.effects.push(Effect::Open(path));
                    if self.overlay() {
                        self.show_folders(false);
                    }
                }
                _ => self.normalize_tree_scroll(),
            }
            return Ok(());
        }
        if self.state.outline
            && let Some(id) = self.headings().get(self.state.outline_cursor)
        {
            self.state.top = self
                .layout
                .row_for(Position {
                    block: *id,
                    byte: 0,
                })
                .min(self.max_top());
            self.state.focus = Some(*id);
            self.state.side_focus = false;
            if self.overlay() {
                self.state.outline = false;
                self.rewrap();
            }
        }

        Ok(())
    }
    fn render(
        &self,
        sidebar: Sidebar,
        offer: String,
        warning: String,
        _next_side: Option<&str>,
    ) -> Vec<String> {
        let mut out = Rows::new(self.size.0, self.size.1, &self.style.reset);
        let header = format!(
            "{}{}{}",
            if self.browsing() {
                self.tree.dir.to_string_lossy().into_owned()
            } else {
                self.name.clone()
            },
            if self.source_preview {
                " | Source preview: document too large; Ask off"
            } else if self.converted {
                " | Converted view"
            } else {
                ""
            },
            if self.state.pinned { " | Pin" } else { "" }
        );
        let controls = self.controls();
        let start = (self.size.0 as usize).saturating_sub(controls.len());
        write!(
            out,
            "{}",
            clip(&visible(&header), 0, start.saturating_sub(1))
        )
        .unwrap();
        out.move_to(start, 0);
        write!(out, "{}", controls).unwrap();
        let side_scroll = sidebar.scroll * sidebar.row_height;
        for y in 0..self.height() {
            out.move_to(0, y + 1);
            if self.side_visible() {
                if !self.overlay() {
                    out.move_to(
                        if self.browsing() {
                            self.side_width()
                        } else {
                            self.side_x().saturating_sub(self.style.separator.len())
                        },
                        y + 1,
                    );
                    write!(out, "{}", self.style.separator.replace('|', "│")).unwrap();
                    out.move_to(self.side_x(), y + 1);
                }
                let header_rows = self.side_header_rows();
                let title = if y == 0 && header_rows > 0 {
                    Some(
                        if self.state.outline {
                            "[Outline]"
                        } else if self.shown_ready {
                            "[Shown] [Files] [Up]"
                        } else {
                            "[Files] [Inbox] [Up]"
                        }
                        .into(),
                    )
                } else if y == 1 && header_rows > 0 {
                    Some(if self.tree_on() {
                        let label = self.folder_label();
                        let location = label
                            .strip_prefix("Tree ")
                            .or_else(|| label.strip_prefix("Shown [Files] "))
                            .unwrap_or(&label);
                        let room = self.side_width().saturating_sub(2);
                        let width = UnicodeWidthStr::width(location);
                        if width > room {
                            format!(
                                "…{}",
                                clip(
                                    location,
                                    width.saturating_sub(room.saturating_sub(1)),
                                    room.saturating_sub(1)
                                )
                            )
                        } else {
                            location.into()
                        }
                    } else {
                        format!("{} · {}", sidebar.label, self.project())
                    })
                } else {
                    None
                };
                let header = title.is_some();
                let text = sidebar
                    .rows
                    .get(side_scroll + y.saturating_sub(header_rows))
                    .cloned()
                    .unwrap_or_default();
                let text = title.unwrap_or(text);
                let selected = !header
                    && sidebar.cursor
                        == (side_scroll + y.saturating_sub(header_rows)) / sidebar.row_height;
                let left = self.parent_width();
                if left > 0 {
                    out.move_to(0, y + 1);
                    let text = if y == 0 {
                        "Parent".into()
                    } else {
                        self.parent
                            .rows()
                            .get(y.saturating_sub(1))
                            .cloned()
                            .unwrap_or_default()
                    };
                    write!(out, "{}", clip(&visible(&text), 0, left.saturating_sub(1))).unwrap();
                    out.move_to(left, y + 1);
                    write!(out, "│").unwrap();
                    out.move_to(left + 1, y + 1);
                }
                // The entry is cut to the width less a one-column margin each side; the chosen row is
                // a highlighted bar (bold when the list does not have the keys).
                let body = clip(
                    &visible(&text),
                    0,
                    self.side_width().saturating_sub(left + 2),
                );
                let pad = self
                    .side_width()
                    .saturating_sub(left + 1 + UnicodeWidthStr::width(body.as_str()));
                let mark = match (selected, self.state.side_focus) {
                    (true, true) => "\x1b[7m",
                    (true, false) => "\x1b[1m",
                    _ => "",
                };
                write!(out, "{mark} {body}{}{}", " ".repeat(pad), self.style.reset).unwrap();
            }
            if self.overlay() {
                continue;
            }
            if self.external_body {
                continue;
            }
            out.move_to(self.doc_x(), y + 1);
            if let Some(row) = self.layout.rows.get(self.state.top + y) {
                let focus = self.state.focus == Some(row.line.block_id);
                write!(
                    out,
                    "{}",
                    if !row.discussion && self.changed_blocks.contains(&row.line.block_id) {
                        format!(
                            "{}!{}{}",
                            self.style.quote,
                            if focus { ">" } else { " " },
                            self.style.reset
                        )
                    } else if focus
                        && (y == 0
                            || self
                                .layout
                                .rows
                                .get(self.state.top + y - 1)
                                .is_none_or(|previous| previous.line.block_id != row.line.block_id))
                    {
                        "› ".into()
                    } else {
                        self.style.idle_gutter.clone()
                    }
                )
                .unwrap();
                let scroll = if row.line.horizontally_scrollable {
                    self.horizontal
                } else {
                    0
                };
                let text = clip(&row.line.plain, scroll, self.width());
                if row.discussion {
                    write!(out, "{}{}{}", self.style.quote, text, self.style.reset).unwrap();
                    continue;
                }
                let byte_start = cell_byte(&row.line.plain, scroll);
                // The block's own colours (heading, code, quote, table), under the selection.
                let ansi = self.kind_ansi(row.line.block_id).to_owned();
                write!(out, "{ansi}").unwrap();
                // What the grapheme is drawn in now: selected or not, and the inline runs it is in.
                let mut now = (false, 0u8);
                for (i, g) in text.grapheme_indices(true) {
                    let p = Position {
                        block: row.line.block_id,
                        byte: row.range.start + byte_start + i,
                    };
                    let highlight = self.state.selection.is_some_and(|s| {
                        let (a, b) = s.ordered();
                        p >= a && p < b
                    }) || {
                        let at = self.matches.partition_point(|m| *m <= p);
                        at > 0
                            && self.matches[at - 1].block == p.block
                            && p.byte < self.matches[at - 1].byte + self.query.len()
                    };
                    let at = byte_start + i;
                    let flags = row
                        .line
                        .inline
                        .iter()
                        .filter(|m| m.start <= at && at < m.end)
                        .fold(0, |f, m| f | m.flags);
                    if (highlight, flags) != now {
                        write!(out, "{}{ansi}{}", self.style.reset, self.inline_ansi(flags))
                            .unwrap();
                        if highlight {
                            write!(out, "{}", self.style.selected).unwrap();
                        }
                        now = (highlight, flags);
                    }
                    write!(out, "{g}").unwrap();
                }
                if now != (false, 0) || !ansi.is_empty() {
                    write!(out, "{}", self.style.reset).unwrap();
                }
            }
        }
        if let Some(menu) = self.menu {
            let at = menu.index();
            let labels = self.menu_labels();
            let x = self.doc_x().min(self.size.0.saturating_sub(1) as usize);
            let width = self.menu_width();
            let height = (labels.len() + 2).min(self.height());
            let top = self.menu_top();
            for row in 0..height {
                out.move_to(x, row + 1);
                if width < 2 {
                    write!(out, "{}", " ".repeat(width)).unwrap();
                    continue;
                }
                if row == 0 || row == height - 1 {
                    let (left, right) = if row == 0 {
                        ('┌', '┐')
                    } else {
                        ('└', '┘')
                    };
                    let more = if row == 0 {
                        top > 0
                    } else {
                        top + height.saturating_sub(2) < labels.len()
                    };
                    let edge = if more && width > 2 {
                        format!(
                            "{}{}",
                            "─".repeat(width - 3),
                            if row == 0 { '▲' } else { '▼' }
                        )
                    } else {
                        "─".repeat(width - 2)
                    };
                    write!(out, "{left}{edge}{right}").unwrap();
                } else {
                    let i = top + row - 1;
                    let label = if matches!(menu, Menu::Controls(_)) {
                        format!(" {}", labels[i])
                    } else {
                        format!(
                            " {}{} ",
                            if at == i {
                                &self.style.focus_gutter
                            } else {
                                &self.style.idle_gutter
                            },
                            labels[i]
                        )
                    };
                    let text = clip(&label, 0, width - 2);
                    let pad = width - 2 - UnicodeWidthStr::width(text.as_str());
                    let muted = match menu {
                        Menu::Controls(_) => labels[i] == "Ask" && self.lacks_source_addresses(),
                        Menu::Block(_) => {
                            (matches!(i, 3 | 4) && self.lacks_source_addresses())
                                || (i == 6 && self.source_preview)
                        }
                    };
                    let selected = matches!(menu, Menu::Controls(_)) && at == i;
                    write!(
                        out,
                        "│{}{text}{}{}│",
                        if selected {
                            &self.style.selected
                        } else if muted {
                            &self.style.code
                        } else {
                            ""
                        },
                        " ".repeat(pad),
                        if selected || muted {
                            &self.style.reset
                        } else {
                            ""
                        },
                    )
                    .unwrap();
                }
            }
        }
        let percent = if self.max_top() == 0 {
            100
        } else {
            self.state.top * 100 / self.max_top()
        };
        let lens_status = if self.changes.is_empty() {
            String::new()
        } else {
            format!(" | Changes since last read {} · d Next", self.changes.len())
        };
        let room = (self.size.0 as usize).saturating_sub(percent.to_string().len() + 4);
        let source = format!(
            "{}{}",
            if self.host.is_empty() {
                String::new()
            } else {
                format!("{}:", self.host)
            },
            self.path.display()
        );
        let label = if self.message.is_empty() {
            let source = visible(&source);
            clip(
                &source,
                UnicodeWidthStr::width(source.as_str()).saturating_sub(room),
                room,
            )
        } else {
            clip(&self.message, 0, room)
        };
        let status = if self.overlay() {
            self.tree.dir.to_string_lossy().into_owned()
        } else if self.external_body {
            self.message.clone()
        } else {
            format!("{label} | {percent}%{lens_status}{warning}{offer}")
        };
        out.move_to(0, self.size.1.saturating_sub(2) as usize);
        write!(out, "{}", clip(&visible(&status), 0, self.size.0 as usize)).unwrap();
        let footer = if self.overlay() {
            fit_hints(
                &[("Choose file".into(), 8), ("Close: preview".into(), 7)],
                self.size.0 as usize,
            )
        } else if self.external_body {
            let mut hints = vec![("Browse files".into(), 8)];
            if self.return_to.is_some() {
                hints.push(("Return to original".into(), 8));
            }
            fit_hints(&hints, self.size.0 as usize)
        } else if let Some((kind, text, _)) = &self.composer {
            format!(
                "{} · block {}: {} | Enter send · Esc cancel",
                kind,
                self.state.focus.unwrap_or(0),
                visible(text)
            )
        } else if let Some(s) = &self.search {
            format!("Search: /{}", visible(s))
        } else {
            let mut hints = vec![("Drag to select · Copy / Ask above".into(), 8)];
            if self.state.updated {
                hints.push(("File updated · r to refresh".into(), 10));
            }
            fit_hints(&hints, self.size.0 as usize)
        };
        out.move_to(0, self.size.1.saturating_sub(1) as usize);
        let start = if self.overlay() || self.external_body {
            0
        } else {
            self.footer_caret(&footer).0
        };
        write!(out, "{}", clip(&footer[start..], 0, self.size.0 as usize)).unwrap();
        out.finish()
    }
}
impl App {
    /// The Inbox is the side list (not the outline over it): the part the viewer adds to the reader's.
    fn inbox_on(&self) -> bool {
        !self.state.outline && self.state.side == Side::Inbox
    }
    fn side_cursor(&self) -> usize {
        if self.inbox_on() {
            self.state.inbox_cursor
        } else {
            self.reader.side_cursor()
        }
    }
    fn set_side_cursor(&mut self, n: usize) {
        if self.inbox_on() {
            self.state.inbox_cursor = n
        } else {
            self.reader.set_side_cursor(n)
        }
    }
    fn side_row_height(&self) -> usize {
        if self.inbox_on() { 3 } else { 1 }
    }
    fn side_scroll(&self) -> usize {
        if self.inbox_on() {
            self.state.inbox_scroll
        } else {
            self.reader.side_scroll()
        }
    }
    fn normalize_side_scroll(&mut self) {
        if !self.inbox_on() {
            return self.reader.normalize_tree_scroll();
        }
        let height = (self.height() / self.side_row_height()).max(1);
        let cursor = self.state.inbox_cursor;
        let scroll = &mut self.state.inbox_scroll;
        if cursor < *scroll {
            *scroll = cursor;
        }
        if cursor >= *scroll + height {
            *scroll = cursor + 1 - height;
        }
    }

    fn new(path: &Path, hooks: Hooks) -> io::Result<Self> {
        let style = Style::default();
        let size = terminal::size()?;
        let home =
            PathBuf::from(env::var_os("HOME").ok_or_else(|| io::Error::other("HOME missing"))?);
        let host = env::var("HOSTNAME")
            .ok()
            .or_else(|| fs::read_to_string("/etc/hostname").ok())
            .unwrap_or_default()
            .trim()
            .split('.')
            .next()
            .unwrap_or_default()
            .to_owned();
        let absolute = fs::canonicalize(path)?;
        let tree = if absolute.is_dir() {
            absolute.clone()
        } else {
            absolute.parent().unwrap_or(Path::new("/")).into()
        };
        let mut reader = Reader::new(
            DocInfo {
                path: absolute.to_string_lossy().into_owned(),
                name: absolute.to_string_lossy().into_owned(),
                project: None,
                host,
                converted: false,
            },
            style,
            size.0,
            size.1,
        );
        reader.tree = Tree::at(tree);
        let mut app = Self {
            reader,
            copy_hook: hooks.copy,
            ask_hook: Arc::new(Mutex::new(hooks.ask)),
            inbox: Inbox::default(),
            feed: home.join(".local/state/mdv/feed.jsonl"),
            feed_stamp: None,
            file_stamp: None,
            thread_stamp: None,
            pending_thread: None,
            seen_store: mdv::lens::default_store(),
            conversion: None,
            lens_warning: None,
        };
        app.reader.tree.list()?;
        app.poll_feed();
        if absolute.is_dir() {
            app.state.side = Side::Tree;
            app.external_side = true;
            app.state.side_focus = true;
            app.show_text("Choose a file in Tree. Enter opens; Esc returns.");
        } else {
            app.open(&absolute, true)?;
        }
        Ok(app)
    }
    fn save_seen(&mut self, path: &Path, src: &str) {
        if let Some(store) = &self.seen_store
            && let Err(error) = mdv::lens::mark_seen(store, path, src)
        {
            self.lens_warning = Some(format!("Could not save last-read content: {error}"));
        }
    }
    fn leave_document(&mut self) {
        if self.content_available && mdv::lens::is_watched(&self.path) {
            self.save_seen(&self.path.clone(), &self.src.clone());
        }
    }
    fn update_changes(&mut self) {
        self.changes = self
            .seen_store
            .as_ref()
            .and_then(|store| mdv::lens::changes(store, &self.path, &self.src))
            .unwrap_or_default();
        self.changed_blocks = changed_blocks(&self.src, &self.doc, &self.changes);
    }
    fn poll_threads(&mut self) -> bool {
        if let Some(receiver) = &self.pending_thread
            && let Ok(result) = receiver.try_recv()
        {
            if let Some(id) = self.pending_ask.clone() {
                self.ask_done(&id, result.map(String::from));
            }
            self.pending_thread = None;
        }
        let store = mdv::threads::store_path();
        let observed = stamp(&store);
        if observed == self.thread_stamp {
            return false;
        }
        match mdv::threads::read(&store) {
            Ok(events) if events != self.threads => {
                self.thread_stamp = observed;
                if let Some(warning) = mdv::threads::warning(&store) {
                    self.message = warning;
                }
                self.set_threads(events);
                true
            }
            Err(error) => {
                self.thread_stamp = observed;
                self.message = format!("Thread store: {error}");
                false
            }
            Ok(_) => {
                if let Some(warning) = mdv::threads::warning(&store) {
                    self.message = warning;
                }
                self.thread_stamp = observed;
                false
            }
        }
    }
    fn open(&mut self, path: &Path, fresh: bool) -> io::Result<()> {
        let path = fs::canonicalize(path)?;
        if path.is_dir() {
            self.reader.tree.dir = path;
            self.state.tree_cursor = 0;
            self.state.tree_scroll = 0;
            return self.reader.tree.list();
        }
        let leaving =
            (path != self.path && self.content_available && mdv::lens::is_watched(&self.path))
                .then(|| (self.path.clone(), self.src.clone()));
        let anchor = if fresh { None } else { self.reading_anchor() };
        self.conversion = None;

        let ext = path
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase();
        match ext.as_str() {
            "docx" | "xlsx" | "pptx" | "potx" | "pdf" => {
                let home = PathBuf::from(env::var_os("HOME").unwrap_or_default());
                use sha2::{Digest, Sha256};
                let mut hash = Sha256::new();
                io::copy(&mut fs::File::open(&path)?, &mut hash)?;
                let folder = home
                    .join(".cache/mdv/conv")
                    .join(format!("{:x}", hash.finalize()));
                fs::create_dir_all(&folder)?;
                let converter = converter();
                let log = fs::File::create(folder.join("conversion.log"))?;
                let child = mdv::process::command(converter)
                    .arg("convert")
                    .arg(&path)
                    .arg("-o")
                    .arg(&folder)
                    .stdin(Stdio::null())
                    .stdout(Stdio::from(log.try_clone()?))
                    .stderr(Stdio::from(log))
                    .spawn()?;
                self.show_text("Converting document... You can scroll, navigate or quit.");
                if fresh {
                    self.state.new_doc();
                }
                self.conversion = Some(Conversion {
                    child,
                    folder,
                    anchor,
                    fresh,
                });
                self.message = "Converting".into();
            }
            "md" | "markdown" | "txt" | "log" | "rs" | "py" | "sh" | "bash" | "zsh" | "js"
            | "ts" | "tsx" | "jsx" | "json" | "jsonl" | "toml" | "yaml" | "yml" | "csv" | "tsv"
            | "c" | "h" | "cpp" | "css" | "html" | "svg" | "xml" | "sql" | "java" | "go"
            | "swift" | "" => {
                let bytes = fs::read(&path)?;
                let src = String::from_utf8_lossy(&bytes).into_owned();
                self.reader.markdown = matches!(ext.as_str(), "md" | "markdown");
                let baseline = self
                    .seen_store
                    .as_ref()
                    .and_then(|store| mdv::lens::baseline(store, &path));
                let pinned = self.state.pinned;
                self.state.pinned = false;
                let unchanged = self.content_available && self.src == src;
                self.content_available = !fresh;
                self.reader.set_text(&src, baseline.as_deref());
                if unchanged && !fresh {
                    self.reader.install(src, self.markdown, anchor, false);
                }
                self.state.pinned = pinned;
                if fresh {
                    self.message.clear();
                }
            }
            _ => {
                self.show_text(&format!("Not shown here\n{}", path.display()));
                if fresh {
                    self.state.new_doc();
                }
                self.message = "Not shown here".into();
            }
        }
        if let Some((old_path, old_src)) = leaving {
            self.save_seen(&old_path, &old_src);
        }
        self.path = path.clone();
        self.name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        self.update_changes();
        self.thread_stamp = None;
        let events = match mdv::threads::read(&mdv::threads::store_path()) {
            Ok(events) => events,
            Err(error) => {
                self.message = format!("Thread store: {error}");
                Vec::new()
            }
        };
        self.set_threads(events);
        self.composer = None;
        self.converted = false;
        self.file_stamp = stamp(&path);
        self.menu = None;
        if fresh {
            self.state.side_focus = false;
        }
        Ok(())
    }
    fn poll_feed(&mut self) {
        let current = stamp(&self.feed);
        if current == self.feed_stamp && self.inbox.entries.is_empty() {
            return;
        }
        if current == self.feed_stamp {
            return;
        }
        let cursor_id = self
            .inbox
            .entries
            .get(self.state.inbox_cursor)
            .map(|o| o.id.clone());
        match read_feed(&self.feed) {
            Ok(offers) => {
                self.inbox.update(offers);
                self.feed_stamp = current;
                if let Some(id) = cursor_id {
                    self.state.inbox_cursor = self
                        .inbox
                        .entries
                        .iter()
                        .position(|o| o.id == id)
                        .unwrap_or(0);
                }
            }
            Err(e) => self.message = visible(&e.to_string()),
        }
    }
    fn tick(&mut self) -> bool {
        let before = (
            self.feed_stamp,
            self.file_stamp,
            self.message.clone(),
            self.conversion.is_some(),
        );
        self.poll_feed();
        let threads_changed = self.poll_threads();
        if let Some(mut conv) = self.conversion.take() {
            match conv.child.try_wait() {
                Ok(Some(status)) => {
                    if status.success() {
                        let stem = self.path.file_name().unwrap_or_default().to_string_lossy();
                        let md = conv.folder.join(format!("{stem}.md"));
                        match fs::read_to_string(md) {
                            Ok(src) => {
                                self.install(src, true, conv.anchor, conv.fresh);
                                self.converted = true;
                                self.message = "Converted view".into();
                            }
                            Err(e) => {
                                self.message = format!(
                                    "Conversion output unavailable: {}",
                                    visible(&e.to_string())
                                )
                            }
                        }
                    } else {
                        self.message = format!(
                            "Conversion failed ({status}); see {}",
                            conv.folder.join("conversion.log").display()
                        );
                    }
                }
                Ok(None) => self.conversion = Some(conv),
                Err(e) => self.message = format!("Conversion failed: {e}"),
            }
        }
        let current = stamp(&self.path);
        if current != self.file_stamp && !self.path.as_os_str().is_empty() {
            self.file_stamp = current;
            if current.is_none() {
                self.state.updated = true;
                self.message = "File unavailable · r to retry".into();
            } else if self.composer.is_some() {
                self.state.updated = true;
                self.message =
                    "File updated; draft retained · cancel and refresh before sending".into();
            } else if self.state.file_changed() {
                let p = self.path.clone();
                if let Err(e) = self.open(&p, false) {
                    self.message = format!("Reload failed: {e}");
                }
            } else {
                self.message = "File updated · r to refresh".into();
            }
        }
        threads_changed
            || before
                != (
                    self.feed_stamp,
                    self.file_stamp,
                    self.message.clone(),
                    self.conversion.is_some(),
                )
    }
    fn side_len(&self) -> usize {
        if self.state.outline {
            self.headings().len()
        } else {
            match self.state.side {
                Side::Tree => self.reader.tree.len(),
                Side::Inbox => self.inbox.entries.len(),
                Side::Off | Side::Shown => 0,
            }
        }
    }
    fn side_enter(&mut self) -> io::Result<()> {
        match self.state.side {
            Side::Tree => {
                if let TreeStep::Open(p) = self.reader.tree_activate()? {
                    self.open(&p, true)?;
                    if self.overlay() {
                        self.state.side = Side::Off;
                        self.external_side = false;
                        self.rewrap();
                    }
                }
            }
            Side::Inbox => {
                if let Some(p) = self
                    .inbox
                    .entries
                    .get(self.state.inbox_cursor)
                    .map(|o| PathBuf::from(&o.path))
                {
                    self.open(&p, true)?;
                    self.inbox.arrivals = 0;
                    if self.overlay() {
                        self.state.side = Side::Off;
                        self.external_side = false;
                        self.rewrap();
                    }
                }
            }
            Side::Off | Side::Shown => {}
        }
        Ok(())
    }
    fn side_label(&self) -> String {
        if self.state.outline {
            "Outline".into()
        } else {
            match self.state.side {
                Side::Tree => self.reader.folder_label(),
                Side::Inbox => format!("Inbox +{}", self.inbox.arrivals),
                Side::Off | Side::Shown => String::new(),
            }
        }
    }
    fn side_rows(&self) -> Vec<String> {
        if self.state.outline {
            self.headings()
                .iter()
                .map(|id| {
                    self.doc.blocks[*id]
                        .heading_path
                        .last()
                        .cloned()
                        .unwrap_or_default()
                })
                .collect()
        } else {
            match self.state.side {
                Side::Tree => self.reader.tree.rows(),
                Side::Inbox => self
                    .inbox
                    .entries
                    .iter()
                    .flat_map(|o| {
                        let title = if o.title.is_empty() {
                            Path::new(&o.path)
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned()
                        } else {
                            o.title.clone()
                        };
                        vec![
                            format!("{} | {}", o.agent, o.project),
                            title,
                            format!(
                                "{}{}",
                                age(o.ts),
                                if o.repeats > 1 {
                                    format!(" shown again ×{}", o.repeats)
                                } else {
                                    String::new()
                                }
                            ),
                        ]
                    })
                    .collect(),
                Side::Off | Side::Shown => Vec::new(),
            }
        }
    }
}

impl Reader {
    /// The diagram blocks of the document: fingerprint and source.
    pub fn diagrams(&self) -> Vec<(u64, String)> {
        if self.external_body {
            return vec![];
        }
        if !self.markdown || self.source_preview {
            return Vec::new();
        }
        self.doc
            .blocks
            .iter()
            .filter_map(|b| Some((b.fingerprint, mdv::diagram_source(&self.src, b)?)))
            .collect()
    }
    /// The columns a picture in the document is as wide as.
    pub fn text_columns(&self) -> u16 {
        self.width() as u16
    }
    /// The host draws diagrams: the rows each picture it has takes (the others show their source).
    pub fn set_diagram_rows(&mut self, rows: HashMap<u64, u16>) {
        if self.diagram_rows.as_ref() != Some(&rows) {
            self.diagram_rows = Some(rows);
            self.rewrap();
        }
    }
    /// Where the pictures on screen go, as far as they show.
    pub fn diagram_places(&self) -> Vec<DiagramPlace> {
        let Some(sizes) = &self.diagram_rows else {
            return Vec::new();
        };
        if self.overlay() {
            return Vec::new();
        }
        let (top, bottom) = (self.state.top, self.state.top + self.height());
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.layout.rows.len() {
            let row = &self.layout.rows[i];
            let block = &self.doc.blocks[row.line.block_id];
            let rows = sizes.get(&block.fingerprint).copied().unwrap_or(0) as usize;
            if block.kind != Kind::Mermaid || row.discussion || rows == 0 {
                i += 1;
                continue;
            }
            // The `diagram` row, then the picture's rows.
            let (from, to) = (i + 1, i + 1 + rows);
            let (a, b) = (from.max(top), to.min(bottom));
            if a < b {
                out.push(DiagramPlace {
                    fingerprint: block.fingerprint,
                    x: (self.doc_x() + 2) as u16,
                    y: (a - top + 1) as u16,
                    cols: self.width() as u16,
                    rows: (b - a) as u16,
                    skip: (a - from) as u16,
                });
            }
            // Past the block's own rows that follow (its gap).
            i = to;
            while self
                .layout
                .rows
                .get(i)
                .is_some_and(|r| r.line.block_id == row.line.block_id && !r.discussion)
            {
                i += 1;
            }
        }
        out
    }
    pub fn set_text(&mut self, text: &str, baseline: Option<&str>) {
        self.load_succeeded();
        let mut end = text.len().min(mdv::MAX_RENDER.saturating_add(4));
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let text = &text[..end];
        let baseline =
            baseline.filter(|old| old.len() <= mdv::MAX_RENDER && text.len() <= mdv::MAX_RENDER);
        if self.content_available && self.src == text {
            self.pending_text = None;
            return;
        }
        if self.content_available && (self.state.pinned || self.composer.is_some()) {
            self.pending_text = Some((text.into(), baseline.map(String::from)));
            self.state.updated = true;
            self.message = "File updated · r to refresh".into();
            return;
        }
        let fresh = !self.content_available;
        if fresh {
            self.message.clear();
        }
        let anchor = self.position();
        self.pending_text = None;
        self.install(text.into(), self.markdown, anchor, fresh);
        self.changes = baseline
            .filter(|_| !self.source_preview)
            .map(|old| mdv::lens::diff_lines(old, text))
            .unwrap_or_default();
        self.changed_blocks = changed_blocks(&self.src, &self.doc, &self.changes);
        self.insert_threads();
    }
    fn refresh(&mut self) {
        if let Some((text, baseline)) = self.pending_text.take() {
            let pinned = self.state.pinned;
            self.state.pinned = false;
            self.set_text(&text, baseline.as_deref());
            self.state.pinned = pinned;
        } else {
            self.refresh_requested = true;
        }
    }
    pub fn set_threads(&mut self, events: Vec<mdv::threads::Event>) {
        self.threads = events
            .into_iter()
            .filter(|e| e.path == self.path.to_string_lossy())
            .collect();
        self.rewrap();
    }
    pub fn set_style(&mut self, style: Style) {
        let top = self.state.top;
        self.style = style;
        self.rewrap();
        self.state.top = top.min(self.max_top());
    }
    pub fn resize(&mut self, width: u16, height: u16) {
        self.size = (width, height);
        self.rewrap();
        self.state.top = self.state.top.min(self.max_top());
    }
    /// Returns false to close; key release events are ignored.
    pub fn key(&mut self, key: KeyEvent) -> bool {
        match self.handle_key(key) {
            Ok(close) => !close,
            Err(error) => {
                self.message = visible(&error.to_string());
                true
            }
        }
    }
    /// Coordinates are relative to this reader's top-left; row 0 is the header.
    pub fn mouse(&mut self, mouse: MouseEvent) {
        if self.browsing()
            && !self.overlay()
            && usize::from(mouse.column) < self.parent_width()
            && mouse.row > 1
            && mouse.kind == MouseEventKind::Down(MouseButton::Left)
        {
            match self.parent.enter(mouse.row as usize - 2) {
                Ok(TreeStep::Into) => {
                    std::mem::swap(&mut self.tree, &mut self.parent);
                    self.folder_changed();
                }
                Ok(TreeStep::Open(path)) => self.effects.push(Effect::Open(path)),
                Ok(TreeStep::Confirm(path)) => {
                    self.message = format!("Link to {}: click again to follow", path.display())
                }
                _ => {}
            }
            return;
        }
        if self.external_body
            && mouse.row > 0
            && !self.in_side(mouse.column, mouse.row)
            && !self.popup_open()
        {
            return;
        }

        if let Err(error) = self.handle_mouse(mouse) {
            self.message = visible(&error.to_string());
        }
    }
    pub fn tick(&mut self) -> bool {
        false
    }
    /// The side list as drawn: the outline, or the folder list.
    fn sidebar(&self) -> Sidebar {
        if self.shown_on() {
            return Sidebar {
                rows: self.shown.clone(),
                label: "[Shown] Files".into(),
                cursor: self.state.shown_cursor,
                scroll: self.state.shown_scroll,
                row_height: 1,
            };
        }
        if self.tree_on() {
            return Sidebar {
                rows: self.tree.rows(),
                label: self.folder_label(),
                cursor: self.state.tree_cursor,
                scroll: self.state.tree_scroll,
                row_height: 1,
            };
        }
        let rows = self
            .headings()
            .iter()
            .map(|id| {
                self.doc.blocks[*id]
                    .heading_path
                    .last()
                    .cloned()
                    .unwrap_or_default()
            })
            .collect();
        Sidebar {
            rows,
            label: "Outline".into(),
            cursor: self.side_cursor(),
            scroll: self.side_scroll(),
            row_height: 1,
        }
    }
    pub fn draw(&self) -> Vec<String> {
        self.render(self.sidebar(), String::new(), String::new(), None)
    }
    fn footer_caret(&self, footer: &str) -> (usize, Option<usize>) {
        let caret = if self.composer.is_some() {
            Some(footer.len() - " | Enter send · Esc cancel".len())
        } else {
            self.search.as_ref().map(|_| footer.len())
        };
        let width = self.size.0.max(1) as usize;
        let mut start = 0;
        if let Some(caret) = caret {
            let cells = UnicodeWidthStr::width(&footer[..caret]);
            start = cell_byte(footer, cells.saturating_sub(width - 1));
            if UnicodeWidthStr::width(&footer[start..caret]) >= width {
                start += footer[start..].graphemes(true).next().map_or(0, str::len);
            }
        }
        (
            start,
            caret.map(|end| UnicodeWidthStr::width(&footer[start..end])),
        )
    }
    pub fn cursor(&self) -> Option<(u16, u16)> {
        if self.external_body || self.overlay() || self.side_visible() && self.state.side_focus {
            return None;
        }

        if self.size.0 == 0 || self.size.1 == 0 {
            return None;
        }
        let footer = if let Some((kind, text, _)) = &self.composer {
            format!(
                "{} · block {}: {} | Enter send · Esc cancel",
                kind,
                self.state.focus.unwrap_or(0),
                visible(text)
            )
        } else if let Some(search) = &self.search {
            format!("Search: /{}", visible(search))
        } else {
            return None;
        };
        self.footer_caret(&footer)
            .1
            .map(|x| (x as u16, self.size.1 - 1))
    }
    /// Whether keys are text now (the search or the question box), not commands.
    pub fn typing(&self) -> bool {
        self.composer.is_some() || self.search.is_some()
    }
    pub fn has_effects(&self) -> bool {
        !self.effects.is_empty()
    }
    pub fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }
    pub fn ask_done(&mut self, req_id: &str, result: Result<String, String>) {
        if self.pending_ask.as_deref() != Some(req_id) {
            return;
        }
        self.pending_ask = None;
        self.message = result
            .map(|state| format!("Saved · {state}"))
            .unwrap_or_else(|e| format!("Not confirmed: {e}"));
    }
    pub fn top(&self) -> usize {
        self.state.top
    }
    pub fn selected_text(&self) -> Option<String> {
        self.state
            .selection
            .filter(|s| s.start != s.end)
            .map(|s| self.layout.text_copy(s))
    }
    pub fn position(&self) -> Option<(u64, Position)> {
        self.reading_anchor()
    }
    pub fn set_position(&mut self, (hash, pos): (u64, Position)) {
        if self.doc.blocks.is_empty() {
            return;
        }
        let block = self
            .doc
            .blocks
            .iter()
            .position(|b| b.fingerprint == hash)
            .unwrap_or(pos.block.min(self.doc.blocks.len() - 1));
        self.state.top = self
            .layout
            .row_for(Position {
                block,
                byte: pos.byte,
            })
            .min(self.max_top());
    }
}
fn next_request_id() -> u128 {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        << 16)
        | (SEQUENCE.fetch_add(1, Ordering::Relaxed) as u128 & 0xffff)
}

impl App {
    fn apply_navigation(&mut self) -> io::Result<()> {
        if std::mem::take(&mut self.refresh_requested) {
            let path = self.path.clone();
            self.open(&path, false)?;
        }
        self.execute_effects()
    }
    fn key(&mut self, key: KeyEvent) -> io::Result<bool> {
        if key.kind == KeyEventKind::Release {
            return Ok(false);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('z') {
            SIGNAL.store(SUSPEND, Ordering::SeqCst);
            return Ok(false);
        }
        let code = match key.code {
            KeyCode::Char(c) => {
                KeyCode::Char(command_key(c, key.modifiers.contains(KeyModifiers::SHIFT)))
            }
            other => other,
        };
        if self.composer.is_none() && self.search.is_none() && self.menu.is_none() {
            if matches!(code, KeyCode::Char('T' | 't')) {
                self.state.cycle();
                self.external_side = self.state.side != Side::Off;
                self.rewrap();
                return Ok(false);
            }
            if code == KeyCode::Esc && self.side_visible() {
                self.state.outline = false;
                self.state.side = Side::Off;
                self.external_side = false;
                self.state.side_focus = false;
                self.rewrap();
                return Ok(false);
            }
            if !self.state.outline
                && self.external_side
                && (self.state.side_focus || self.overlay())
            {
                let cursor = self.side_cursor();
                let last = self.side_len().saturating_sub(1);
                match code {
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.set_side_cursor((cursor + 1).min(last))
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.set_side_cursor(cursor.saturating_sub(1))
                    }
                    KeyCode::PageDown | KeyCode::Char(' ') => {
                        self.set_side_cursor((cursor + self.height()).min(last))
                    }
                    KeyCode::PageUp => self.set_side_cursor(cursor.saturating_sub(self.height())),
                    KeyCode::Char('g') => self.set_side_cursor(0),
                    KeyCode::Char('G') => self.set_side_cursor(last),
                    KeyCode::Enter => self.side_enter()?,
                    KeyCode::Backspace | KeyCode::Char('h') if self.state.side == Side::Tree => {
                        self.reader.tree_up()?;
                    }
                    _ => {
                        let close = !self.reader.key(key);
                        self.apply_navigation()?;
                        return Ok(close);
                    }
                }
                self.normalize_side_scroll();
                self.external_side = self.state.side != Side::Off;
                return Ok(false);
            }
        }
        let close = !self.reader.key(key);
        self.apply_navigation()?;
        Ok(close)
    }
    fn mouse(&mut self, mouse: MouseEvent) -> io::Result<()> {
        if mouse.kind == MouseEventKind::Down(MouseButton::Left)
            && self.reader.header_click(mouse.column, mouse.row)
        {
            return self.apply_navigation();
        }
        let y = mouse.row as usize;
        if self.composer.is_none()
            && self.menu.is_none()
            && !self.state.outline
            && self.external_side
            && y > 0
            && y <= self.height()
            && self.reader.in_side(mouse.column, mouse.row)
        {
            match mouse.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    self.state.side_focus = true;
                    self.set_side_cursor(
                        (self.side_scroll()
                            + (y - 1).saturating_sub(self.side_header_rows())
                                / self.side_row_height())
                        .min(self.side_len().saturating_sub(1)),
                    );
                    self.side_enter()?;
                }
                MouseEventKind::ScrollDown => self.set_side_cursor(
                    (self.side_cursor() + 3).min(self.side_len().saturating_sub(1)),
                ),
                MouseEventKind::ScrollUp => {
                    self.set_side_cursor(self.side_cursor().saturating_sub(3))
                }
                _ => {}
            }
            self.normalize_side_scroll();
            self.external_side = self.state.side != Side::Off;
        } else {
            self.reader.mouse(mouse);
        }
        self.apply_navigation()
    }
    #[cfg(test)]
    fn copy(&mut self, link: bool) -> io::Result<()> {
        self.reader.copy(link)?;
        self.execute_effects()
    }
    fn execute_effects(&mut self) -> io::Result<()> {
        for effect in self.take_effects() {
            match effect {
                Effect::Return => {}
                Effect::Copy(mut text) => {
                    if self.copy_link
                        && let Some(offer) = self
                            .inbox
                            .entries
                            .iter()
                            .find(|o| Path::new(&o.path) == self.path)
                    {
                        text = format!("/d/{}", offer.id);
                    }

                    let outcome = (self.copy_hook)(&text);
                    self.copy_done(outcome);
                }
                Effect::Ask(mut event) => {
                    match fs::read_to_string(&self.path) {
                        Ok(current) if current == self.src => {}
                        Ok(_) => {
                            self.message =
                                "Original passage moved or changed; refresh before sending".into();
                            self.composer = Some((event.kind, event.text, false));
                            self.pending_ask = None;
                            continue;
                        }
                        Err(error) => {
                            self.message = format!("Cannot send: {error}");
                            self.composer = Some((event.kind, event.text, false));
                            self.pending_ask = None;
                            continue;
                        }
                    }
                    event.project = Some(
                        self.project
                            .clone()
                            .filter(|p| !p.is_empty())
                            .unwrap_or_else(|| mdv::threads::project(&event.path)),
                    );
                    event.feed_id = mdv::threads::feed(&event.path)
                        .and_then(|v| v["id"].as_str().map(String::from));
                    let id = event.req_id.clone();
                    if let Err(error) = self.submit(event) {
                        self.ask_done(&id, Err(error.to_string()));
                    }
                }
                Effect::Retry(id) => {
                    let result =
                        mdv::threads::read(&mdv::threads::store_path()).and_then(|events| {
                            if !mdv::threads::retryable(&events, &id) {
                                return Err(io::Error::other("question is not retryable"));
                            }
                            let event = events
                                .into_iter()
                                .find(|e| e.kind == "ask" && e.req_id == id)
                                .ok_or_else(|| io::Error::other("saved question missing"))?;
                            self.submit(event)
                        });
                    if let Err(error) = result {
                        self.ask_done(&id, Err(error.to_string()));
                    }
                }
                Effect::Open(path) => {
                    self.open(&path, true)?;
                    if self.overlay() {
                        self.state.side = Side::Off;
                        self.external_side = false;
                        self.rewrap();
                    }
                }
                // The standalone viewer offers no host list, and draws no diagrams.
                Effect::Shown(..) | Effect::Diagram(_) => {}
                Effect::FocusAgent { project } => {
                    self.message = mdv::threads::focus_agent(
                        &self.path.to_string_lossy(),
                        Some(project.as_str()).filter(|p| !p.is_empty()),
                    )
                    .unwrap_or_else(|error| error);
                }
            }
        }
        Ok(())
    }
    fn submit(&mut self, event: mdv::threads::Event) -> io::Result<()> {
        let binary = env::current_exe()?;
        let (sender, receiver) = std::sync::mpsc::channel();
        let ask = Arc::clone(&self.ask_hook);
        std::thread::spawn(move || {
            let result = ask
                .lock()
                .map_err(|e| e.to_string())
                .and_then(|mut hook| mdv::threads::submit_with_hook(event, &binary, &mut **hook));
            let _ = sender.send(result);
        });
        self.pending_thread = Some(receiver);
        Ok(())
    }
    fn draw(&self) -> io::Result<()> {
        let offer = self
            .inbox
            .entries
            .iter()
            .find(|o| Path::new(&o.path) == self.path)
            .map(|o| format!(" | shown by {} | {}", o.agent, age(o.ts)))
            .unwrap_or_default();
        let warning = self
            .lens_warning
            .as_ref()
            .map(|s| format!(" | {s}"))
            .unwrap_or_default();
        let rows = self.render(
            Sidebar {
                rows: self.side_rows(),
                label: self.side_label(),
                cursor: self.side_cursor(),
                scroll: self.side_scroll(),
                row_height: self.side_row_height(),
            },
            offer,
            warning,
            Some(self.state.side.next().name()),
        );
        let mut out = io::stdout();
        queue!(out, Hide)?;
        for (y, row) in rows.iter().enumerate() {
            queue!(out, MoveTo(0, y as u16), Clear(ClearType::CurrentLine))?;
            write!(out, "{row}")?;
        }
        if let Some((x, y)) = self.cursor() {
            queue!(out, MoveTo(x, y), Show)?;
        }
        out.flush()
    }
}

#[derive(Clone, Default)]
struct Cell {
    text: String,
    style: String,
}
struct Rows {
    cells: Vec<Vec<Cell>>,
    x: usize,
    y: usize,
    style: String,
    reset: String,
}
impl Rows {
    fn new(width: u16, height: u16, reset: &str) -> Self {
        Self {
            cells: vec![
                vec![
                    Cell {
                        text: " ".into(),
                        style: String::new()
                    };
                    width as usize
                ];
                height as usize
            ],
            x: 0,
            y: 0,
            style: String::new(),
            reset: reset.into(),
        }
    }
    fn move_to(&mut self, x: usize, y: usize) {
        self.x = x;
        self.y = y;
    }
    fn finish(self) -> Vec<String> {
        self.cells
            .into_iter()
            .map(|row| {
                let mut out = String::new();
                let mut style = String::new();
                for cell in row {
                    if cell.style != style {
                        out.push_str(&self.reset);
                        out.push_str(&cell.style);
                        style = cell.style;
                    }
                    out.push_str(&cell.text);
                }
                if !style.is_empty() {
                    out.push_str(&self.reset);
                }
                out
            })
            .collect()
    }
}
impl io::Write for Rows {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut rest = std::str::from_utf8(bytes).map_err(io::Error::other)?;
        while !rest.is_empty() {
            if rest.starts_with("\x1b[")
                && let Some(end) = rest.find('m')
            {
                let sgr = &rest[..end + 1];
                if sgr == self.reset {
                    self.style.clear();
                } else {
                    self.style.push_str(sgr);
                }
                rest = &rest[end + 1..];
                continue;
            }

            let g = rest.graphemes(true).next().unwrap();
            let width = UnicodeWidthStr::width(g);
            if let Some(row) = self.cells.get_mut(self.y) {
                if width == 0 {
                    if let Some(cell) = self.x.checked_sub(1).and_then(|x| row.get_mut(x)) {
                        cell.text.push_str(g);
                    }
                } else if self.x + width <= row.len() {
                    // Erase both halves when an overlay meets a wide character.
                    if row[self.x].text.is_empty() && self.x > 0 {
                        row[self.x - 1].text = " ".into();
                    }
                    if self.x + width < row.len() && row[self.x + width].text.is_empty() {
                        row[self.x + width].text = " ".into();
                    }
                    row[self.x] = Cell {
                        text: g.into(),
                        style: self.style.clone(),
                    };
                    for cell in &mut row[self.x + 1..self.x + width] {
                        *cell = Cell {
                            text: String::new(),
                            style: self.style.clone(),
                        };
                    }
                }
            }
            self.x += width;
            rest = &rest[g.len()..];
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The hints that fit `width` cells, joined by ` | `, in their order: the ones with the lowest
/// rank go first (the later one among equals), and a hint is never cut. When even the best
/// one is wider than the row, the row is cut at the width as any text is.
fn fit_hints(hints: &[(String, u8)], width: usize) -> String {
    let mut keep: Vec<usize> = (0..hints.len()).collect();
    let text = |keep: &[usize]| {
        keep.iter()
            .map(|i| hints[*i].0.as_str())
            .collect::<Vec<_>>()
            .join(" | ")
    };
    while keep.len() > 1 && UnicodeWidthStr::width(text(&keep).as_str()) > width {
        let drop = (0..keep.len())
            .min_by_key(|k| (hints[keep[*k]].1, std::cmp::Reverse(*k)))
            .unwrap_or(0);
        keep.remove(drop);
    }
    text(&keep)
}
fn clip(text: &str, start: usize, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for g in text[cell_byte(text, start)..].graphemes(true) {
        let w = UnicodeWidthStr::width(g);
        if used + w > width {
            break;
        }
        out.push_str(g);
        used += w;
    }
    out
}
pub fn run(path: &Path, options: ViewOptions, hooks: Hooks) -> Result<(), String> {
    run_terminal(path, options, hooks).map_err(|e| e.to_string())
}
fn run_terminal(path: &Path, options: ViewOptions, hooks: Hooks) -> io::Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other(
            "mdv view requires an interactive terminal",
        ));
    }
    let mut app = App::new(path, hooks)?;
    app.project = options.project;
    if options.look.is_some() || options.dark {
        app.style = Style::for_look(options.look.unwrap_or(mdv::Look::Portal), options.dark);
        app.rewrap();
    }
    let old_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        old_hook(info);
    }));
    let _terminal = Terminal::enter(&app.style)?;
    let mut last = Instant::now();
    let mut painted = Instant::now();
    let mut dirty = true;
    let result = (|| -> io::Result<()> {
        loop {
            match SIGNAL.swap(0, Ordering::SeqCst) {
                2 | 15 => break,
                s if s == SUSPEND => {
                    restore();
                    unsafe {
                        raise(STOP);
                    }
                    activate(&app.style)?;
                    let (width, height) = terminal::size()?;
                    app.resize(width, height);
                    dirty = true;
                }
                _ => {}
            }
            if dirty || painted.elapsed() >= Duration::from_secs(60) {
                app.draw()?;
                dirty = false;
                painted = Instant::now();
            }
            if event::poll(Duration::from_millis(100))? {
                dirty = true;
                match event::read()? {
                    Event::Key(key) => match app.key(key) {
                        Ok(true) => break,
                        Ok(false) => {}
                        Err(e) => app.message = visible(&e.to_string()),
                    },
                    Event::Mouse(mouse) => {
                        if let Err(e) = app.mouse(mouse) {
                            app.message = visible(&e.to_string());
                        }
                    }
                    Event::Resize(w, h) => {
                        app.resize(w, h);
                    }
                    Event::Paste(s) => {
                        if let Some((_, text, cancel)) = app.composer.as_mut() {
                            let remaining = 2000usize.saturating_sub(text.chars().count());
                            text.extend(s.chars().filter(|c| !c.is_control()).take(remaining));
                            *cancel = false;
                        } else if let Some(search) = app.search.as_mut() {
                            search.push_str(&s);
                        }
                    }
                    _ => {}
                }
            }
            if last.elapsed() >= Duration::from_millis(500) {
                dirty |= app.tick();
                last = Instant::now();
            }
        }
        Ok(())
    })();
    app.leave_document();
    drop(_terminal);
    if let Some(warning) = &app.lens_warning {
        eprintln!("{}", visible(warning));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn change_lines_map_to_blocks_and_deletions() {
        let src = "# 제목\n\n한글 문단\n다음 줄\n\n## 끝\n";
        let doc = parse(src);
        let change = |new| mdv::lens::Change { old: 0..0, new };
        assert_eq!(changed_blocks(src, &doc, &[change(2..4)]), vec![1]);
        assert_eq!(changed_blocks(src, &doc, &[change(1..1)]), vec![1]);
        assert_eq!(changed_blocks(src, &doc, &[change(5..5)]), vec![2]);
        assert_eq!(changed_blocks(src, &doc, &[change(6..6)]), vec![2]);
        assert!(changed_blocks("", &parse(""), &[change(0..0)]).is_empty());
        let mut app = fixture(src);
        app.changed_blocks = vec![0, 2];
        app.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.state.focus, Some(2));
        app.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.state.focus, Some(0));
    }
    #[test]
    fn lens_lifecycle() {
        if env::var_os("J4_LENS_CHILD").is_none() {
            let home = env::temp_dir().join(format!("mdv-j4-{}", mdv::threads::new_id()));
            fs::create_dir_all(&home).unwrap();
            let name = format!(
                "{}::lens_lifecycle",
                module_path!().split_once("::").unwrap().1
            );
            let output = mdv::process::command(env::current_exe().unwrap())
                .args(["--exact", &name, "--nocapture"])
                .env("HOME", &home)
                .env("J4_LENS_CHILD", "1")
                .env("MDV_THREADS_FILE", home.join("threads.jsonl"))
                .env("MDV_ASK_DRYRUN", home.join("dry-run"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let home = PathBuf::from(env::var_os("HOME").unwrap());
        let watched = home.join("STATE.md");
        let other = home.join("notes.md");
        fs::write(&watched, "# 처음\n\n본문\n").unwrap();
        fs::write(&other, "# 일반 문서\n").unwrap();
        let store = mdv::lens::default_store().unwrap();
        let mut app = fixture("");
        app.seen_store = Some(store.clone());
        app.open(&watched, true).unwrap();
        assert!(app.changes.is_empty());
        assert!(!store.exists(), "opening must not save a snapshot");
        app.open(&other, true).unwrap();
        assert_eq!(
            mdv::lens::changes(&store, &watched, "# 처음\n\n본문\n"),
            Some(vec![])
        );
        let snapshots = fs::read_dir(&store).unwrap().count();
        app.leave_document();
        assert_eq!(fs::read_dir(&store).unwrap().count(), snapshots);
        fs::write(&watched, "# 고침\n\n본문\n").unwrap();
        app.open(&watched, true).unwrap();
        assert_eq!(app.changed_blocks, vec![0]);
        let baseline = mdv::lens::changes(&store, &watched, "# 처음\n\n본문\n");
        assert_eq!(baseline, Some(vec![]));
        fs::write(&watched, "# 고침\n\n새 본문\n").unwrap();
        app.open(&watched, false).unwrap();
        assert_eq!(app.changed_blocks, vec![0, 1]);
        assert_eq!(
            mdv::lens::changes(&store, &watched, "# 처음\n\n본문\n"),
            baseline
        );
        // A second reader still sees the changes while the first reader stays open.
        let mut second = fixture("");
        second.seen_store = Some(store.clone());
        second.open(&watched, true).unwrap();
        assert_eq!(second.changed_blocks, app.changed_blocks);
        app.leave_document();
        assert_eq!(mdv::lens::changes(&store, &watched, &app.src), Some(vec![]));
        app.open(&other, true).unwrap();
        assert!(app.changes.is_empty());
        assert!(app.changed_blocks.is_empty());
        // Save failure must keep navigation and reading available.
        app.open(&watched, true).unwrap();
        let blocked = home.join("not-a-directory");
        fs::write(&blocked, "x").unwrap();
        app.seen_store = Some(blocked);
        app.open(&other, true).unwrap();
        assert!(app.content_available);
        assert!(
            app.lens_warning
                .as_ref()
                .unwrap()
                .contains("Could not save")
        );
    }
    #[test]
    fn the_footer_drops_the_least_needed_hints_and_never_cuts_one() {
        let hints: Vec<(String, u8)> = [
            ("y markdown (m)", 8),
            ("d 바뀐 곳", 2),
            ("a Go to agent", 1),
            ("s 재전송", 0),
            ("o Outline", 5),
            ("f side", 3),
            ("Tab block", 6),
            ("/ search", 7),
            ("q quit", 9),
        ]
        .iter()
        .map(|(t, r)| (t.to_string(), *r))
        .collect();
        let all = hints
            .iter()
            .map(|h| h.0.as_str())
            .collect::<Vec<_>>()
            .join(" | ");
        let w = |s: &str| UnicodeWidthStr::width(s);
        assert_eq!(fit_hints(&hints, w(&all)), all, "all of them when they fit");
        // One cell less: the lowest rank (the resend hint) goes, in the middle of the row.
        assert!(!fit_hints(&hints, w(&all) - 1).contains("재전송"));
        assert!(fit_hints(&hints, w(&all) - 1).contains("Go to agent"));
        // At any width, what is shown fits and holds whole hints only.
        for width in 6..=w(&all) {
            let row = fit_hints(&hints, width);
            assert!(w(&row) <= width, "{width}: {row}");
            assert!(
                row.split(" | ").all(|h| hints.iter().any(|x| x.0 == h)),
                "{row}"
            );
        }
        // The best ones stay longest.
        assert_eq!(fit_hints(&hints, 23), "y markdown (m) | q quit");
        assert_eq!(fit_hints(&hints, 22), "q quit");
        // Narrower than the last hint: cut like any text.
        assert_eq!(fit_hints(&hints, 3), "q quit");
    }
    #[test]
    fn clipping() {
        assert_eq!(clip("가나다", 2, 3), "나");
    }
    #[test]
    fn feed_uses_json_parser() {
        let dir = env::temp_dir().join(format!("mdv-feed-{}", mdv::threads::new_id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("view_feed_unit.jsonl");
        fs::write(&path,"bad\n{\"id\":\"one\",\"path\":\"/a\\tb\",\"agent\":\"build\",\"project\":\"52\",\"ts\":\"2026-10-12T09:00:00+0900\"}\n").unwrap();
        let offers = read_feed(&path).unwrap();
        assert_eq!(offers.len(), 1);
        assert_eq!(offers[0].path, "/a\tb");
        assert_eq!(offers[0].ts, 1791763200);
    }
    pub(super) fn fixture(src: &str) -> App {
        let mut reader = Reader::new(
            DocInfo {
                path: String::new(),
                name: String::new(),
                project: None,
                host: "test".into(),
                converted: false,
            },
            Style::default(),
            120,
            24,
        );
        reader.set_text(src, None);
        App {
            reader,
            copy_hook: Hooks::default().copy,
            ask_hook: Arc::new(Mutex::new(Hooks::default().ask)),
            inbox: Inbox::default(),
            feed: PathBuf::new(),
            feed_stamp: None,
            file_stamp: None,
            thread_stamp: None,
            pending_thread: None,
            seen_store: None,
            conversion: None,
            lens_warning: None,
        }
    }
    #[test]
    fn menu_refusals_close_for_keyboard_and_mouse() {
        let text = "a".repeat(mdv::MAX_RENDER + 1);
        for mouse in [false, true] {
            for item in [3, 4] {
                let mut app = fixture(&text);
                app.state.focus = Some(0);
                app.reader
                    .key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                assert_eq!(app.menu, Some(Menu::Block(0)));
                if mouse {
                    app.reader.mouse(MouseEvent {
                        kind: MouseEventKind::Down(MouseButton::Left),
                        column: 3,
                        row: (item + 2) as u16,
                        modifiers: KeyModifiers::NONE,
                    });
                } else {
                    for _ in 0..item {
                        app.reader
                            .key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
                    }
                    app.reader
                        .key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                }
                assert!(app.menu.is_none(), "mouse={mouse}, item={item}");
                assert!(app.composer.is_none());
                assert!(
                    app.reader
                        .draw()
                        .iter()
                        .any(|row| row.contains("Ask/Comment requires source-addressed text"))
                );
                assert!(app.take_effects().is_empty());
            }
        }
    }

    #[test]
    fn menu_preserves_composer_checkbox_and_other_refusals() {
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let mut app = fixture("# Normal\n");
        app.state.focus = Some(0);
        app.menu = Some(Menu::Block(1));
        app.reader.key(enter);
        assert_eq!(app.menu, Some(Menu::Block(1)));
        assert_eq!(app.state.copy_mode, CopyMode::Markdown);
        app.menu = Some(Menu::Block(4));
        app.reader.key(enter);
        assert!(app.menu.is_none());
        assert_eq!(app.composer.as_ref().unwrap().0, "ask");
        app.composer = None;
        app.pending_ask = Some("saving".into());
        app.menu = Some(Menu::Block(4));
        app.reader.key(enter);
        assert!(app.menu.is_none());
        assert_eq!(app.message, "Saving; please wait");
        app.pending_ask = None;
        app.menu = Some(Menu::Block(6));
        app.reader.key(enter);
        assert!(app.menu.is_none());
        assert_eq!(app.message, "No saved question to retry in this block");
        assert!(app.take_effects().is_empty());
        app.menu = Some(Menu::Block(5));
        app.reader.key(enter);
        assert!(app.menu.is_none());
        assert!(matches!(
            app.take_effects().as_slice(),
            [Effect::FocusAgent { .. }]
        ));
    }

    #[test]
    fn menu_mutes_actions_without_source_addresses() {
        for text in ["# Normal\n", &"a".repeat(mdv::MAX_RENDER + 1)] {
            let mut app = fixture(text);
            app.state.focus = Some(0);
            app.reader
                .key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            for _ in 0..4 {
                app.reader
                    .key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
            }
            assert_eq!(app.menu, Some(Menu::Block(4)));
            for label in ["Comment", "Ask the agent", "s Retry blocked question"] {
                let rows = app.reader.draw();
                let row = rows.iter().find(|row| row.contains(label)).unwrap();
                assert_eq!(row.contains(&app.style.code), app.source_preview, "{label}");
            }
        }
        for (converted, available) in [(true, true), (false, false)] {
            let mut app = fixture("# Text\n");
            app.converted = converted;
            app.content_available = available;
            app.menu = Some(Menu::Block(3));
            let rows = app.reader.draw();
            for label in ["Comment", "Ask the agent"] {
                assert!(
                    rows.iter()
                        .find(|row| row.contains(label))
                        .unwrap()
                        .contains(&app.style.code)
                );
            }
        }
    }

    #[test]
    fn oversized_reader_bounds_utf8_source_and_disables_composer() {
        let text = format!("{}한글", "a".repeat(mdv::MAX_RENDER - 1));
        let mut app = fixture(&text);
        app.resize(120, 40);
        assert!(app.source_preview);
        assert_eq!(app.src.len(), mdv::MAX_RENDER - 1);
        assert_eq!(app.doc.blocks.len(), 1);
        assert!(app.reader.draw()[0].contains("Source preview"));
        assert_eq!(app.reader.draw().len(), 40);
        app.state.focus = Some(0);
        app.send_thread("ask".into(), "why?".into()).unwrap();
        assert!(
            !app.take_effects()
                .iter()
                .any(|e| matches!(e, Effect::Ask(_)))
        );
        app.show_text("Not shown here");
        assert!(!app.source_preview);
    }

    #[test]
    fn copy_hook_receives_text_and_reports_its_outcome() {
        let mut app = fixture("# Title\n\n본문\n");
        app.state.focus = Some(1);
        let received = Arc::new(Mutex::new(Vec::new()));
        let texts = Arc::clone(&received);
        let mut outcomes = vec![
            CopyOutcome::Copied,
            CopyOutcome::SentToTerminal,
            CopyOutcome::Failed("clipboard unavailable".into()),
        ]
        .into_iter();
        app.copy_hook = Box::new(move |text| {
            texts.lock().unwrap().push(text.to_owned());
            outcomes.next().unwrap()
        });
        app.copy(false).unwrap();
        assert_eq!(app.message, "Copied");
        app.copy(false).unwrap();
        assert_eq!(app.message, "Copy sent via OSC 52 (paste to verify)");
        app.copy(false).unwrap();
        assert_eq!(app.message, "Copy failed: clipboard unavailable");
        assert_eq!(*received.lock().unwrap(), vec!["본문", "본문", "본문"]);
    }
    #[test]
    fn converter_lookup_and_hash_use_no_external_utilities() {
        use std::os::unix::fs::PermissionsExt;
        if env::var_os("MDV_CONVERTER_CHILD").is_none() {
            let root = env::temp_dir().join(format!("mdv-converter-{}", mdv::threads::new_id()));
            fs::create_dir_all(&root).unwrap();
            for name in ["unpress", "override"] {
                let path = root.join(name);
                fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            }
            let name = format!(
                "{}::converter_lookup_and_hash_use_no_external_utilities",
                module_path!().split_once("::").unwrap().1
            );
            let output = mdv::process::command(env::current_exe().unwrap())
                .args(["--exact", &name, "--nocapture"])
                .env("HOME", &root)
                .env("PATH", &root)
                .env("MDV_THREADS_FILE", root.join("threads.jsonl"))
                .env("MDV_ASK_DRYRUN", root.join("dry-run"))
                .env("MDV_CONVERTER_CHILD", "1")
                .env("MDV_CONVERTER", root.join("override"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let root = PathBuf::from(env::var_os("HOME").unwrap());
        assert_eq!(converter(), root.join("override"));
        // This is an isolated child running exactly one test.
        unsafe {
            env::remove_var("MDV_CONVERTER");
        }
        assert_eq!(converter(), root.join("unpress"));
        let path = root.join("document.pdf");
        fs::write(&path, "abc").unwrap();
        let mut app = fixture("");
        app.open(&path, true).unwrap();
        assert_eq!(
            app.conversion.as_ref().unwrap().folder,
            root.join(
                ".cache/mdv/conv/ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
            )
        );
        fs::set_permissions(root.join("unpress"), fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(converter(), PathBuf::from("docconv"));
    }
    #[test]
    fn feed_timestamp_formats_and_bad_records() {
        for text in [
            "2026-10-12T00:00:00Z",
            "2026-10-12T09:00:00+09:00",
            "2026-10-11T19:00:00-0500",
            "2026-10-12T00:00:00.123Z",
        ] {
            assert_eq!(epoch(&serde_json::json!(text)), Some(1791763200));
        }
        assert_eq!(epoch(&serde_json::json!(1791763200.9)), Some(1791763200));
        for text in [
            "bad",
            "2026-02-29T00:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-10-12T25:00:00Z",
            "2026-10-12T00:00:00+2500",
            "2026-10-12T00:00:00.Z",
        ] {
            assert_eq!(epoch(&serde_json::json!(text)), None);
        }
    }
    #[test]
    fn composer_keeps_commands_as_text_and_confirms_cancel() {
        let mut app = fixture("# Target\n\nbody");
        app.state.focus = Some(0);
        app.menu = Some(Menu::Block(3));
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        for c in ['q', 'T', '한'] {
            assert!(
                !app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
                    .unwrap()
            );
        }
        app.size = (40, 20);
        app.rewrap();
        assert_eq!(app.composer.as_ref().unwrap().1, "qT한");
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .unwrap();
        assert!(app.composer.is_some());
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .unwrap();
        assert!(app.composer.is_none());
    }
    #[test]
    fn discussion_rows_never_enter_source_copy() {
        let mut app = fixture(&format!("# Target\n\n{}", "body\n\n".repeat(40)));
        app.reader.threads.push(mdv::threads::Event {
            recipient: None,
            kind: "answer".into(),
            req_id: "fixture".into(),
            path: String::new(),
            feed_id: None,
            project: None,
            block_id: 0,
            range: [0, 9],
            fingerprint: format!("{:016x}", app.doc.blocks[0].fingerprint),
            text: "reply only".into(),
            source: "terminal".into(),
            time: 0,
            agent: None,
            quote: None,
            before: None,
            after: None,
            doc_hash: None,
            selected: None,
        });
        app.rewrap();
        let row = app.layout.rows.iter().position(|r| r.discussion).unwrap();
        assert!(app.layout.point(row, 0).is_none());
        assert!(!app.layout.texts[0].contains("reply only"));
        assert!(app.layout.rows[row].line.plain.contains("Answer ready"));
        let mut answer = app.threads[0].clone();
        answer.text = "second answer".into();
        app.threads.push(answer.clone());
        app.rewrap();
        app.state.top = app
            .layout
            .rows
            .iter()
            .position(|r| r.line.plain.contains("second answer"))
            .unwrap();
        let top = app.state.top;
        answer.text = "third answer".into();
        app.threads.push(answer);
        app.rewrap();
        assert_eq!(app.state.top, top);
        assert!(app.layout.rows[top].line.plain.contains("second answer"));
    }
    #[test]
    fn search_does_not_fire_commands_and_side_changes_keep_selection() {
        let mut app = fixture("# 한글\n\n한글 문장입니다.");
        let sel = Selection {
            start: Position { block: 1, byte: 0 },
            end: Position { block: 1, byte: 6 },
        };
        app.state.selection = Some(sel);
        for c in ['T', 'o', 'o', 'T', 'T'] {
            app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
                .unwrap();
            assert_eq!(app.state.selection, Some(sel));
        }
        assert_eq!(app.state.side, Side::Off);
        app.search = Some(String::new());
        for c in ['q', 'ㅅ', 'ㅡ'] {
            assert!(
                !app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
                    .unwrap()
            );
        }
        assert_eq!(app.search.as_deref(), Some("qㅅㅡ"));
        assert_eq!(app.state.side, Side::Off);
        assert_eq!(app.state.copy_mode, CopyMode::Text);
        app.search = Some("한글".into());
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.matches.len(), 2);
        // Drag endpoints are content positions; resizing cannot alter their bytes.
        app.mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: 3,
            modifiers: KeyModifiers::NONE,
        })
        .unwrap();
        app.mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 6,
            row: 3,
            modifiers: KeyModifiers::NONE,
        })
        .unwrap();
        let selection = app.state.selection.unwrap();
        let text = app.layout.text_copy(selection);
        assert_eq!(text, "한글");
        app.size = (81, 24);
        app.rewrap();
        assert_eq!(app.layout.text_copy(selection), text);
    }
    #[test]
    fn the_folder_list_starts_at_the_document_and_opens_files_as_effects() {
        let folder = env::temp_dir()
            .join(format!("mdv-folders-{}", mdv::threads::new_id()))
            .join("docs");
        fs::create_dir_all(folder.join("sub")).unwrap();
        fs::write(folder.join("one.md"), "# One\n").unwrap();
        fs::write(folder.join("two.md"), "# Two\n").unwrap();
        let mut app = fixture("# One\n");
        app.reader.set_source(DocInfo {
            path: folder.join("one.md").to_string_lossy().into_owned(),
            name: "one.md".into(),
            project: None,
            host: "test".into(),
            converted: false,
        });
        assert!(!app.reader.folders_shown());
        app.reader.show_folders(true);
        assert!(app.reader.folders_shown());
        assert_eq!(app.reader.folder(), folder);
        // Parent and current are separate hit regions left of the document.
        let x = app.reader.parent_width() as u16 + 3;
        assert_eq!(app.reader.side_hit(x, 3), Some(0), "row 0 is ../");
        assert_eq!(app.reader.side_hit(x, 6), Some(3));
        assert_eq!(
            app.reader.side_hit(app.reader.doc_x() as u16 + 3, 3),
            None,
            "the document is not the list"
        );
        assert_eq!(
            app.reader.side_hit(x + 15, 4),
            Some(1),
            "the blank right of a short name is the entry"
        );
        assert_eq!(
            app.reader.side_hit(x, 20),
            None,
            "the blank under the rows is no entry"
        );
        assert!(app.reader.in_side(x, 20));
        app.reader.side_select(3);
        app.reader.side_activate();
        let effects = app.reader.take_effects();
        assert!(
            matches!(effects.as_slice(), [Effect::Open(p)] if p.ends_with("two.md")),
            "{effects:?}"
        );
        // Backspace goes up, a folder is entered with Enter.
        app.reader
            .key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(app.reader.folder(), folder.parent().unwrap());
        let at = app.reader.state.tree_cursor;
        let left = format!("{}/", folder.file_name().unwrap().to_string_lossy());
        assert_eq!(
            app.reader.tree.rows()[at],
            left,
            "up lands on the folder just left"
        );
        // `t` hides the list, `t` shows it again, Esc hides it.
        app.reader
            .key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE));
        assert!(!app.reader.folders_shown());
        app.reader
            .key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE));
        assert!(app.reader.folders_shown());
        app.reader
            .key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.reader.folders_shown());
    }
    #[test]
    fn a_diagram_block_shows_its_source_until_the_host_has_a_picture_then_room_for_it() {
        let src = "# Note\n\n```mermaid\nflowchart LR\n  A --> B\n```\n\nAfter.\n";
        let mut app = fixture(src);
        let r = &mut app.reader;
        let plain = |r: &Reader| -> Vec<String> {
            r.layout
                .rows
                .iter()
                .map(|row| row.line.plain.clone())
                .collect()
        };
        // A host that does not draw diagrams sees the reader as before.
        assert!(!plain(r).iter().any(|l| l.starts_with("diagram")));
        assert_eq!(
            r.diagrams(),
            vec![(
                r.doc.blocks[1].fingerprint,
                "flowchart LR\n  A --> B\n".into()
            )]
        );
        // It draws them, but has no picture yet: the source under a `diagram` row, and Enter opens it.
        r.set_diagram_rows(HashMap::new());
        let rows = plain(r);
        let at = rows
            .iter()
            .position(|l| l == "diagram · Enter opens it in the browser")
            .unwrap();
        assert!(rows[at + 1].contains("flowchart LR"), "{rows:?}");
        assert!(r.diagram_places().is_empty());
        r.state.focus = Some(1);
        r.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let effects = r.take_effects();
        assert!(
            matches!(effects.as_slice(), [Effect::Diagram(s)] if s == "flowchart LR\n  A --> B\n"),
            "{effects:?}"
        );
        assert!(
            r.menu.is_none(),
            "Enter on a diagram opens it, not the block menu"
        );
        // The picture takes 5 rows: blank rows where the source was, the block's gap kept.
        let fp = r.doc.blocks[1].fingerprint;
        r.set_diagram_rows(HashMap::from([(fp, 5)]));
        let rows = plain(r);
        let at = rows.iter().position(|l| l == "diagram").unwrap();
        assert!(rows[at + 1..at + 6].iter().all(String::is_empty));
        assert!(!rows.iter().any(|l| l.contains("flowchart")));
        assert!(rows[at + 6..].iter().any(|l| l == "After."), "{rows:?}");
        let place = r.diagram_places();
        assert_eq!(
            place,
            vec![DiagramPlace {
                fingerprint: fp,
                x: (r.doc_x() + 2) as u16,
                y: (at + 2) as u16,
                cols: r.text_columns(),
                rows: 5,
                skip: 0
            }]
        );
        // Scrolled two rows into the picture: three rows show, from its third row.
        r.state.top = at + 3;
        let place = r.diagram_places();
        assert_eq!((place[0].y, place[0].rows, place[0].skip), (1, 3, 2));
        // Scrolled past it: nothing placed.
        r.state.top = at + 6;
        assert!(r.diagram_places().is_empty());
    }
    #[test]
    fn a_host_list_sits_beside_the_folders_and_acts_through_effects() {
        let mut app = fixture("# One\n");
        let key = |app: &mut App, c: KeyCode| {
            app.reader.key(KeyEvent::new(c, KeyModifiers::NONE));
        };
        app.reader.set_shown(
            vec!["≡ A new".into(), "≡ B".into(), "done (2)".into()],
            vec!["a".into(), "b".into(), "done".into()],
            Some(1),
        );
        app.reader.show_shown(true);
        assert_eq!(app.reader.side_list(), Some(List::Shown));
        assert_eq!(
            app.reader.state.shown_cursor, 1,
            "starts on the open document"
        );
        assert!(
            app.reader.draw()[1].contains("[Shown] [Files]"),
            "{}",
            app.reader.draw()[0]
        );
        let footer = app.reader.draw().last().cloned().unwrap_or_default();
        assert!(
            footer.contains("Copy / Ask above"),
            "the footer offers visible actions: {footer}"
        );
        // A row arriving above leaves the cursor on its entry.
        app.reader.set_shown(
            vec![
                "≡ N new".into(),
                "≡ A new".into(),
                "≡ B".into(),
                "done (2)".into(),
            ],
            vec!["n".into(), "a".into(), "b".into(), "done".into()],
            Some(2),
        );
        assert_eq!(app.reader.shown_cursor(), 2);
        app.reader.set_shown(
            vec!["≡ A new".into(), "≡ B".into(), "done (2)".into()],
            vec!["a".into(), "b".into(), "done".into()],
            Some(1),
        );
        assert_eq!(app.reader.shown_cursor(), 1);
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Char('d'));
        key(&mut app, KeyCode::Char('y'));
        let effects = app.reader.take_effects();
        assert!(
            matches!(
                effects.as_slice(),
                [
                    Effect::Shown(ShownAct::Open, 2),
                    Effect::Shown(ShownAct::Done, 2),
                    Effect::Shown(ShownAct::Copy, 2)
                ]
            ),
            "{effects:?}"
        );
        // T goes to the folders and back; the header names the list; a click on a title switches.
        key(&mut app, KeyCode::Char('T'));
        assert_eq!(app.reader.side_list(), Some(List::Files));
        assert!(
            app.reader.draw()[1].contains("[Files]"),
            "{}",
            app.reader.draw()[0]
        );
        let x = (app.reader.side_x() + app.reader.parent_width() + 1) as u16;
        assert!(app.reader.header_click(x + 3, 1));
        assert_eq!(app.reader.side_list(), Some(List::Shown));
        let x = app.reader.side_x() as u16;
        assert!(app.reader.header_click(x + 12, 1));
        assert_eq!(app.reader.side_list(), Some(List::Files));
        assert!(
            app.reader.header_click(40, 0),
            "the path is clickable while browsing"
        );
        // t puts the list away and brings back the last one; the document is not touched by `d`.
        key(&mut app, KeyCode::Char('t'));
        assert_eq!(app.reader.side_list(), None);
        key(&mut app, KeyCode::Char('t'));
        assert_eq!(app.reader.side_list(), Some(List::Files));
        // Without a host list the header and T do nothing special.
        let mut plain = fixture("# One\n");
        plain.reader.show_folders(true);
        assert!(
            plain.reader.header_click(7, 0),
            "folder paths also work without a host list"
        );
        plain
            .reader
            .key(KeyEvent::new(KeyCode::Char('T'), KeyModifiers::NONE));
        assert_eq!(plain.reader.side_list(), None, "T is the same as t there");
    }
    #[test]
    fn the_folder_label_uses_a_tilde_and_is_cut_from_the_left() {
        let mut app = fixture("");
        let home = env::var("HOME").unwrap();
        app.reader.tree = Tree::at(PathBuf::from(&home).join("notes"));
        assert_eq!(app.reader.folder_label(), "Tree ~/notes");
        app.reader.tree = Tree::at(PathBuf::from(
            "/private/tmp/a-long-folder-name/with/more/guides",
        ));
        app.reader.resize(100, 24);
        let label = app.reader.folder_label();
        assert!(
            label.starts_with("Tree …") && label.ends_with("guides"),
            "{label}"
        );
        assert!(
            UnicodeWidthStr::width(label.as_str()) <= 5 + app.reader.side_columns(),
            "{label}"
        );
        app.reader.show_folders(true);
        assert!(app.reader.draw()[2].contains("guides"));
        app.reader.resize(100, 24);
        let rows = app.reader.draw();
        assert!(rows.iter().any(|r| r.contains('│')), "a drawn divider");
        app.reader.remote_folder("/workspace/docs".into());
        app.reader.resize(60, 24);
        assert!(app.reader.draw()[2].contains("/workspace/docs"));
    }
    #[test]
    fn pinned_file_refresh_and_hidden_tree() {
        let folder = env::temp_dir().join(format!("mdv-files-{}", mdv::threads::new_id()));
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join("visible.md");
        fs::write(&path, "# Before\n").unwrap();
        fs::write(folder.join(".hidden"), "x").unwrap();
        let mut app = fixture("");
        app.reader.tree = Tree::at(folder);
        app.reader.tree.list().unwrap();
        assert!(
            !app.reader
                .tree
                .entries
                .iter()
                .any(|p| p.file_name().unwrap() == ".hidden")
        );
        app.open(&path, true).unwrap();
        app.state.pinned = true;
        fs::write(&path, "# After a change\n").unwrap();
        app.tick();
        assert!(app.state.updated);
        assert_eq!(app.src, "# Before\n");
        app.key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.src, "# After a change\n");
        assert!(!app.state.updated);
        app.state.pinned = false;
        fs::write(&path, "# Follow change\n").unwrap();
        app.tick();
        assert_eq!(app.src, "# Follow change\n");
    }
}
