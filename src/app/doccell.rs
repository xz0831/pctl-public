//! A cell that shows a document the app draws itself: mdv's `Reader` (no process, no tmux pane)
//! fed with the text and the questions of the document, from this computer or another one.
//! Keys, mouse, colours, copy and focus are the app's.
use super::{App, Id, term};
use crate::Core;
use crate::theme::Palette;
use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use mdv::view::{DocInfo, Effect, List, Reader};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style as Tui},
    text::Line,
};
use serde_json::{Value, json};
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

/// How often a document on screen is looked at again for a changed file or a new answer.
const EVERY: Duration = Duration::from_millis(1500);
/// doc_get refuses whole files above this cap; keep it above mdv::MAX_RENDER so Reader can preview.
const LOCAL_CAP: u64 = 4 * 1024 * 1024;
const UNSHOWN: &str = "This file is not shown in this project; return to the shown document to ask";

struct FolderRead {
    path: std::path::PathBuf,
    epoch: u64,
    reply: mpsc::Receiver<Result<Value>>,
}

enum Original {
    Text(Box<Reader>, String, Option<String>),
    Media {
        source: Box<super::media::Source>,
        title: String,
        view: super::gfx::SavedView,
    },
}
impl Original {
    fn reader(&self) -> Option<&Reader> {
        match self {
            Self::Text(r, ..) => Some(r),
            _ => None,
        }
    }
    fn reader_mut(&mut self) -> Option<&mut Reader> {
        match self {
            Self::Text(r, ..) => Some(r),
            _ => None,
        }
    }
    fn title(&self) -> &str {
        match self {
            Self::Text(_, title, _) | Self::Media { title, .. } => title,
        }
    }
}

/// What a cell keeps of its document.
pub(super) enum Body {
    Text,
    Media {
        source: Box<super::media::Source>,
        view: Option<super::gfx::SavedView>,
        generation: u64,
    },
}

pub struct DocCell {
    pub(super) body: Body,
    generation: u64,
    /// The computer and the document's ID.
    pub doc: Id,
    pub title: String,
    pub(super) reader: Option<Reader>,
    pub(super) memory: Option<super::memory::MemoryCell>,
    /// Why there is no reader (yet).
    pub(super) note: String,
    /// What the reader holds, to ask only for what changed.
    stamp: Option<String>,
    pub(super) size: (u16, u16),
    /// The palette the reader's style was made from.
    look: Palette,
    fetching: Option<mpsc::Receiver<Result<Value>>>,
    pub(super) next_fetch: Instant,
    /// Questions on their way to the computer that owns the document.
    sending: Vec<(String, String, mpsc::Receiver<Result<Value>>)>,
    /// A press started a selection here.
    pub pressing: bool,
    pub(super) focus_request: Option<String>,
    /// The person's choice for the folder list of this cell (None: closed), kept per
    /// document in the device view.
    pub(super) list: Option<Option<List>>,
    /// A cell made for the project's list alone (`Documents…`): the project, no document yet.
    pub(super) list_only: Option<Id>,
    /// The folded `done (N)` group of the Shown list is open.
    pub(super) done_open: bool,
    /// The cursor of the Shown list has been put on the open document (once, when the cell is made).
    pub(super) synced: bool,
    /// A file chosen in the folder list: the cell shows it (read by path) in place of the document.
    /// The original reading destination, including its draft and selection, while browsing.
    original: Option<Original>,
    /// The folder of another computer being fetched for the list, and the answer on its way.
    folders: Vec<FolderRead>,
}

pub(crate) use crate::theme::reader_style as style_for;

pub(super) fn set_list(r: &mut Reader, want: Option<List>) {
    match want {
        Some(List::Shown) => r.show_shown(true),
        Some(List::Files) => r.show_folders(true),
        None => r.show_folders(false),
    }
}

impl DocCell {
    /// The registered document's shared form, independent of its local preview.
    pub(super) fn shared_content(&self) -> (&'static str, &Id) {
        let media = match &self.original {
            Some(Original::Media { .. }) => true,
            Some(Original::Text(..)) => false,
            None => matches!(&self.body, Body::Media { source, .. } if source.shown().is_some()),
        };
        (if media { "card" } else { "doc" }, &self.doc)
    }

    fn load_failed(&mut self, why: String) {
        // Recovery must read again even when the file's metadata did not change.
        self.stamp = None;
        self.note = why;
        if let Some(r) = self.reader.as_mut() {
            r.load_failed(&self.note);
        }
    }
    #[cfg(test)]
    pub fn has_reader(&self) -> bool {
        self.reader.is_some()
    }
    #[cfg(test)]
    pub fn draw_rows(&self) -> Vec<String> {
        self.reader.as_ref().map(|r| r.draw()).unwrap_or_default()
    }
    /// A cell made for the project's list alone: no document yet.
    pub fn listing(project: Id, p: &Palette) -> Self {
        let mut dc = Self::new(Id::new(&project.machine, ""), "Documents".into(), p);
        dc.list_only = Some(project);
        dc
    }
    pub(super) fn browsing(&self) -> bool {
        self.original.is_some()
    }
    #[cfg(test)]
    pub(super) fn browsed_path(&self) -> Option<&std::path::Path> {
        if self.original.is_some() {
            self.reader
                .as_ref()
                .filter(|_| matches!(self.body, Body::Text))
                .map(Reader::source_path)
        } else {
            None
        }
    }
    pub fn new(doc: Id, title: String, p: &Palette) -> Self {
        Self {
            doc,
            title,
            reader: None,
            memory: None,
            note: "Opening the document…".into(),
            stamp: None,
            size: (0, 0),
            look: *p,
            fetching: None,
            next_fetch: Instant::now(),
            sending: vec![],
            pressing: false,
            focus_request: None,
            list: None,
            list_only: None,
            done_open: false,
            synced: false,
            body: Body::Text,
            generation: 0,
            original: None,
            folders: vec![],
        }
    }
}

impl App {
    /// The cell on screen that shows this document.
    pub(super) fn doc_cell_of(&self, doc: &Id) -> Option<u32> {
        self.tabs.values().flat_map(|t| t.cells()).find(|id| {
            self.panes
                .get(id)
                .and_then(|p| p.doc.as_ref())
                .is_some_and(|d| &d.doc == doc)
        })
    }
    /// Whether a cell of any tab shows this document (as a reader or as a card).
    pub(super) fn doc_in_cell(&self, doc: &Id) -> bool {
        self.tabs.values().flat_map(|t| t.cells()).any(|id| {
            self.panes.get(&id).is_some_and(|p| {
                p.doc.as_ref().is_some_and(|d| &d.doc == doc) || p.card.as_ref() == Some(doc)
            })
        })
    }
    pub(super) fn is_doc_cell(&self, id: u32) -> bool {
        self.panes.get(&id).is_some_and(|p| p.doc.is_some())
    }
    /// The document row of a cell's document.
    pub(super) fn doc_row_in(&self, id: u32) -> Option<&super::DocRow> {
        let d = &self.panes.get(&id)?.doc.as_ref()?.doc;
        self.docs
            .iter()
            .find(|r| r.machine == d.machine && r.id == d.name)
    }
    /// Put a document in a cell, in place of what it showed.
    pub(super) fn put_doc(&mut self, cell: u32, d: &super::DocRow) -> bool {
        if !self.doc_can_replace(cell) {
            return false;
        }
        let pal = self.pal;
        self.retire_media_input(cell);
        self.stash_doc_pane(cell);
        let mut dc = DocCell::new(Id::new(&d.machine, &d.id), d.title.clone(), &pal);
        dc.list = self.folders_at.get(&dc.doc).copied();
        let pane = self.panes.entry(cell).or_default();
        let old = pane.agent.take();
        pane.view.next = None;
        pane.card = None;
        pane.doc = Some(dc);
        self.release(old);
        self.sel = None;
        true
    }
    fn reader_can_leave(&mut self, cell: u32) -> bool {
        if let Some(r) = self.reader_in(cell).filter(|r| r.typing()) {
            r.say("Finish or cancel the current question or search before leaving this file");
            return false;
        }
        true
    }
    pub(super) fn doc_can_replace(&mut self, cell: u32) -> bool {
        if !self.reader_can_leave(cell) {
            return false;
        }
        if self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .and_then(|dc| dc.original.as_ref())
            .and_then(Original::reader)
            .is_some_and(Reader::typing)
        {
            if let Some(r) = self.reader_in(cell) {
                r.say("Return to the original document to finish or cancel its question or search");
            }
            return false;
        }
        true
    }
    /// Remember where the person was in the document this cell shows, before the cell lets go.
    pub(super) fn stash_doc_pane(&mut self, cell: u32) {
        let at = self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .filter(|dc| dc.memory.is_none())
            .and_then(|dc| {
                Some((
                    dc.doc.clone(),
                    dc.original
                        .as_ref()
                        .and_then(Original::reader)
                        .or_else(|| {
                            (dc.original.is_none() && matches!(dc.body, Body::Text))
                                .then_some(dc.reader.as_ref())
                                .flatten()
                        })?
                        .position()?,
                ))
            });
        if let Some((doc, at)) = at {
            self.read_at.insert(doc, at);
        }
        let chosen = self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .and_then(|dc| Some((dc.doc.clone(), dc.list?)));
        if let Some((doc, on)) = chosen {
            self.folders_at.insert(doc, on);
        }
    }

    /// The documents on screen: collect what was fetched, fetch again when due, deliver the
    /// reader's questions and copies. Whether anything needs drawing.
    /// A reader on screen has its caret in a question or a search being typed.
    pub(super) fn text_entry_open(&self) -> bool {
        self.visible().into_iter().any(|id| {
            self.live_typing(id)
                || self
                    .panes
                    .get(&id)
                    .and_then(|p| p.doc.as_ref())
                    .and_then(|d| d.reader.as_ref())
                    .is_some_and(|r| r.cursor().is_some())
        })
    }
    pub(super) fn drive_docs(&mut self, core: &Core) -> bool {
        let mut dirty = false;
        for cell in self.visible() {
            if self.is_doc_cell(cell) {
                dirty |= self.drive_doc(core, cell);
            }
        }
        dirty
    }
    /// The theme changed: the reader draws the new colours without losing its place.
    fn follow_theme_in(&mut self, cell: u32) -> bool {
        let pal = self.pal;
        let Some(dc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()) else {
            return false;
        };
        if dc.look == pal {
            return false;
        }
        dc.look = pal;
        if let Some(r) = dc.reader.as_mut() {
            r.set_style(style_for(&pal));
        }
        true
    }
    #[cfg(test)]
    pub(super) fn drive_docs_theme_only(&mut self) {
        for cell in self.visible() {
            self.follow_theme_in(cell);
        }
    }
    fn drive_doc(&mut self, core: &Core, cell: u32) -> bool {
        self.sync_question_source(cell);
        let mut dirty = self.follow_theme_in(cell);
        // An answer to the last fetch.
        let got = self
            .panes
            .get_mut(&cell)
            .and_then(|p| p.doc.as_mut())
            .and_then(|dc| dc.fetching.as_ref().map(|rx| rx.try_recv()));
        match got {
            Some(Ok(answer)) => {
                if let Some(dc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()) {
                    dc.fetching = None;
                }
                dirty |= self.apply_doc(cell, answer);
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                if let Some(dc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()) {
                    dc.fetching = None;
                }
            }
            _ => {}
        }
        // Fetch again.
        let due = self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .filter(|dc| {
                matches!(dc.body, Body::Text)
                    && (dc.list_only.is_none() || dc.original.is_some())
                    && dc.fetching.is_none()
                    && Instant::now() >= dc.next_fetch
            })
            .map(|dc| (dc.doc.clone(), dc.stamp.clone()));
        if let Some((doc, have)) = due {
            self.fetch_doc(core, cell, doc, have);
        }
        // Questions that were sent.
        let mut done = vec![];
        if let Some(dc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()) {
            let mut i = 0;
            while i < dc.sending.len() {
                match dc.sending[i].2.try_recv() {
                    Err(mpsc::TryRecvError::Empty) => i += 1,
                    answer => {
                        let (req, path, _) = dc.sending.remove(i);
                        done.push((
                            req,
                            path,
                            answer.unwrap_or_else(|_| Err(anyhow::anyhow!("no answer"))),
                        ));
                    }
                }
            }
        }
        for (req, path, answer) in done {
            let result = answer.and_then(|v| match v["ok"].as_bool() {
                Some(false) => Err(anyhow::anyhow!(
                    "{}",
                    v["error"].as_str().unwrap_or("not confirmed")
                )),
                _ => Ok(v["state"].as_str().unwrap_or("Saved").to_string()),
            });
            if let Some(dc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()) {
                let result = result.map_err(|e| format!("{e:#}"));
                for r in dc
                    .reader
                    .iter_mut()
                    .chain(dc.original.iter_mut().filter_map(Original::reader_mut))
                {
                    if r.source_path() == std::path::Path::new(&path) {
                        r.ask_done(&req, result.clone());
                    }
                }
            }
            // The saved question and its delivery are in the store now.
            if let Some(dc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()) {
                dc.next_fetch = Instant::now();
            }
            dirty = true;
        }
        if let Some(r) = self.reader_in(cell) {
            dirty |= r.tick();
        }
        dirty |= self.folder_fetch(cell);
        dirty |= self.reader_effects(core, cell);
        dirty
    }
    /// A folder of another computer that the list asks for is fetched at its owner (names and kinds);
    /// the answer goes to the reader. A computer whose pctl does not list folders keeps the note.
    fn folder_fetch(&mut self, cell: u32) -> bool {
        use mdv::reader::RemoteEntry;
        let epoch = self.navigator_in(cell).map_or(0, |r| r.folder_epoch());
        let mut done = vec![];
        if let Some(dc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()) {
            dc.folders.retain(|read| {
                if read.epoch != epoch {
                    return false;
                }
                match read.reply.try_recv() {
                    Err(mpsc::TryRecvError::Empty) => true,
                    answer => {
                        done.push((
                            read.path.clone(),
                            answer.unwrap_or_else(|_| Err(anyhow::anyhow!("no answer"))),
                        ));
                        false
                    }
                }
            });
        }
        let dirty = !done.is_empty();
        for (path, answer) in done {
            if let Some(r) = self.navigator_in(cell) {
                match answer {
                    Ok(v) => {
                        let entries: Vec<RemoteEntry> =
                            serde_json::from_value(v["entries"].clone()).unwrap_or_default();
                        r.folder_listing(&path, entries, v["more"].as_u64().unwrap_or(0) as usize);
                    }
                    Err(e) => r.folder_failed(&path, &format!("{e:#}")),
                }
            }
        }
        while let Some(path) = self.navigator_in(cell).and_then(|r| r.take_folder_want()) {
            let (machine, duplicate) = self
                .panes
                .get(&cell)
                .and_then(|p| p.doc.as_ref())
                .map(|d| {
                    (
                        d.doc.machine.clone(),
                        d.folders
                            .iter()
                            .any(|read| read.epoch == epoch && read.path == path),
                    )
                })
                .unwrap_or_default();
            if duplicate {
                continue;
            }
            let reply = self.request(&machine, json!({"op":"folder_list","path":path}), None);
            if let (Some(reply), Some(dc)) = (
                reply,
                self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()),
            ) {
                dc.folders.push(FolderRead { path, epoch, reply });
            } else if let Some(r) = self.navigator_in(cell) {
                r.folder_failed(&path, "the computer is not reachable");
            }
        }
        dirty
    }
    pub(super) fn reader_in(&mut self, cell: u32) -> Option<&mut Reader> {
        let dc = self.panes.get_mut(&cell)?.doc.as_mut()?;
        matches!(dc.body, Body::Text).then_some(())?;
        dc.reader.as_mut()
    }
    pub(super) fn navigator_in(&mut self, cell: u32) -> Option<&mut Reader> {
        self.panes.get_mut(&cell)?.doc.as_mut()?.reader.as_mut()
    }

    fn question_doc_in(&self, cell: u32, path: &str) -> Option<Id> {
        let dc = self.panes.get(&cell)?.doc.as_ref()?;
        if dc.original.is_none() {
            return Some(dc.doc.clone());
        }
        let project = dc
            .list_only
            .as_ref()
            .map(|p| p.name.as_str())
            .or_else(|| self.doc_row_in(cell).map(|d| d.project.as_str()))?;
        self.docs
            .iter()
            .chain(&self.done_docs)
            .find(|d| d.machine == dc.doc.machine && d.path == path && d.project == project)
            .map(|d| Id::new(&d.machine, &d.id))
    }
    fn sync_question_source(&mut self, cell: u32) {
        let Some(dc) = self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .filter(|d| d.original.is_some())
        else {
            return;
        };
        let Some(path) = dc
            .reader
            .as_ref()
            .map(|r| r.source_path().to_string_lossy().into_owned())
        else {
            return;
        };
        let unavailable = self.question_doc_in(cell, &path).is_none();
        if let Some(r) = self.reader_in(cell) {
            r.set_ask_unavailable(unavailable.then_some(UNSHOWN));
        }
    }
    fn fetch_doc(&mut self, core: &Core, cell: u32, doc: Id, have: Option<String>) {
        if self.refused(&doc.machine).is_some() {
            let note = format!(
                "{} is not reachable; trying again",
                self.label(&doc.machine)
            );
            if let Some(dc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()) {
                dc.next_fetch = Instant::now() + EVERY;
                if dc.reader.is_none() {
                    dc.note = note;
                }
            }
            return;
        }
        let memory_path = self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .and_then(|d| d.memory.as_ref())
            .map(|m| m.path.clone());
        let is_memory = memory_path.is_some();
        let browse = self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .and_then(|d| {
                d.original.as_ref().and_then(|_| {
                    matches!(d.body, Body::Text).then_some(
                        d.reader
                            .as_ref()?
                            .source_path()
                            .to_string_lossy()
                            .into_owned(),
                    )
                })
            });
        let project = self
            .doc_row_in(cell)
            .map(|d| d.project.clone())
            .unwrap_or_default();
        let rx = if let Some(path) = memory_path {
            let notes = path.strip_prefix("notes:").map(String::from);
            let op = match &notes {
                Some(project) => json!({"op":"notes_view","project":project}),
                None => json!({"op":"memory_view","path":path}),
            };
            if doc.machine.is_empty() {
                let (tx, rx) = mpsc::channel();
                let core = core.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(match notes {
                        Some(project) => core.registry().and_then(|r| {
                            crate::notes::view(&crate::notes::project(&r, Some(&project))?)
                        }),
                        None => crate::memory::request(&op),
                    });
                });
                Some(rx)
            } else {
                self.request(&doc.machine, op, None)
            }
        } else if doc.machine.is_empty() {
            let (tx, rx) = mpsc::channel();
            let core = core.clone();
            std::thread::spawn(move || {
                let _ = tx.send(match browse {
                    Some(path) => core.doc_browse(&path, &project, have.as_deref(), LOCAL_CAP),
                    None => core.doc_get(&doc.name, have.as_deref(), LOCAL_CAP),
                });
            });
            Some(rx)
        } else {
            let mut op = match &browse {
                Some(path) => json!({"op": "doc_browse", "path": path, "project": project}),
                None => json!({"op": "doc_get", "doc": doc.name}),
            };
            if let Some(h) = &have {
                op["have"] = json!(h);
            }
            self.request(&doc.machine, op, None)
        };
        if let Some(dc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()) {
            dc.fetching = rx;
            dc.next_fetch = Instant::now()
                + if is_memory {
                    Duration::from_secs(30)
                } else {
                    EVERY
                };
        }
    }
    /// A fetched document: the first one opens the reader, later ones change it in place.
    pub(super) fn apply_doc(&mut self, cell: u32, answer: Result<Value>) -> bool {
        if self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .is_some_and(|d| !matches!(d.body, Body::Text))
        {
            return false;
        }
        if self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .is_some_and(|d| d.memory.is_some())
        {
            return self.apply_memory(cell, answer);
        }
        let pal = self.pal;
        let (w, h) = self
            .panes
            .get(&cell)
            .map_or((1, 1), |p| (p.inner.width.max(1), p.inner.height.max(1)));
        let label = self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .map(|dc| self.label(&dc.doc.machine))
            .unwrap_or_default();
        let project = self.doc_row_in(cell).map(|d| d.project.clone());
        let folders_listed = self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .and_then(|dc| self.mach(&dc.doc.machine))
            .is_some_and(|m| m.can("folders"));
        let Some(dc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()) else {
            return false;
        };
        let v = match answer {
            Ok(v) if v["ok"].as_bool() != Some(false) => v,
            other => {
                let why = match other {
                    Ok(v) => v["error"].as_str().unwrap_or("failed").to_string(),
                    Err(e) => format!("{e:#}"),
                };
                dc.load_failed(why);
                return true;
            }
        };
        if v["unchanged"] == json!(true) {
            return dc.reader.as_mut().is_some_and(Reader::load_succeeded);
        }
        if let Some(size) = v["too_big"].as_u64() {
            dc.load_failed(format!(
                "{} is too large to show here ({} KB); open it on the computer that has it",
                dc.title,
                size / 1024
            ));
            return true;
        }
        let Some(text) = v["text"].as_str() else {
            dc.load_failed("The document owner returned no text".into());
            return true;
        };
        let events: Vec<mdv::threads::Event> =
            serde_json::from_value(v["threads"].clone()).unwrap_or_default();
        dc.stamp = v["stamp"].as_str().map(String::from);
        let (fresh, doc) = (dc.reader.is_none(), dc.doc.clone());
        let info = DocInfo {
            name: v["title"].as_str().unwrap_or(&dc.title).to_string(),
            path: v["path"].as_str().unwrap_or_default().to_string(),
            project: v["project"].as_str().map(String::from).or(project),
            host: if dc.doc.machine.is_empty() {
                String::new()
            } else {
                label.clone()
            },
            converted: false,
        };
        let remote = !dc.doc.machine.is_empty();
        let wanted = dc.list.unwrap_or(None);
        let mut switched = false;
        let reader = match &mut dc.reader {
            Some(r) => {
                // Another file (chosen in the folder list): its own place and name, the list stays.
                if r.source_path() != std::path::Path::new(&info.path) {
                    r.set_source(info);
                    switched = true;
                }
                r
            }
            slot => {
                let start = std::path::Path::new(&info.path)
                    .parent()
                    .map(std::path::Path::to_path_buf);
                let r = slot.insert(Reader::new(info, style_for(&pal), w, h));
                match start.filter(|_| remote && folders_listed) {
                    Some(dir) => r.remote_folder(dir),
                    None if remote => {
                        r.folders_note(Some(format!("folders of {label} are not listed yet")))
                    }
                    None => {}
                }
                set_list(r, wanted);
                r
            }
        };
        dc.size = (w, h);
        // The text first: threads on an empty reader have no block to sit under.
        reader.set_text(text, None);
        reader.set_threads(events);
        if switched {
            // A new file: what the last one said ("Reloaded in place…") is not about this one.
            reader.say("");
        }
        if fresh
            && dc.original.is_none()
            && let Some(at) = self.read_at.get(&doc)
        {
            reader.set_position(*at);
        }
        self.sync_question_source(cell);
        true
    }

    /// What the reader wants done outside itself: copy, send a question, go to an agent.
    fn reader_effects(&mut self, core: &Core, cell: u32) -> bool {
        let effects = self
            .navigator_in(cell)
            .map(|r| r.take_effects())
            .unwrap_or_default();
        let dirty = !effects.is_empty();
        for e in effects {
            if self
                .panes
                .get(&cell)
                .and_then(|p| p.doc.as_ref())
                .is_some_and(|d| d.memory.is_some())
                && !matches!(e, Effect::Copy(_))
            {
                self.say("Memory is read-only");
                continue;
            }
            match e {
                Effect::Return => {
                    self.return_to_document(cell);
                }
                Effect::Copy(text) => {
                    // The text is here, with the person, whichever computer the document is on.
                    let outcome = crate::view::copy(&text, false);
                    if let Some(r) = self.reader_in(cell) {
                        r.copy_done(outcome);
                    }
                }
                Effect::Ask(event) => {
                    let req = event.req_id.clone();
                    let Some(doc) = self.question_doc_in(cell, &event.path) else {
                        if let Some(r) = self.reader_in(cell) {
                            r.ask_done(&req, Err(UNSHOWN.into()));
                        }
                        continue;
                    };
                    let rx = if doc.machine.is_empty() {
                        let (tx, rx) = mpsc::channel();
                        let core = core.clone();
                        std::thread::spawn(move || {
                            let ask = crate::action::Ask::New(Box::new(event));
                            let state = crate::action::do_action(
                                &core,
                                &crate::action::Actor::Person {
                                    device: "app".into(),
                                },
                                crate::action::Action::DocAsk { id: doc.name, ask },
                            )
                            .into_result();
                            let _ = tx.send(state);
                        });
                        Some(rx)
                    } else {
                        let op = json!({"op": "act", "action": "doc_ask", "doc": doc.name, "event": event});
                        self.request(&doc.machine, op, Some(super::ACT_WITHIN))
                    };
                    self.sending_in(cell, req, rx);
                }
                Effect::Retry(req) => {
                    let path = self
                        .reader_in(cell)
                        .map(|r| r.source_path().to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let Some(doc) = self.question_doc_in(cell, &path) else {
                        if let Some(r) = self.reader_in(cell) {
                            r.ask_done(&req, Err("Return to the shown document to retry".into()));
                        }
                        continue;
                    };
                    let rx = if doc.machine.is_empty() {
                        let (tx, rx) = mpsc::channel();
                        let (core, req) = (core.clone(), req.clone());
                        std::thread::spawn(move || {
                            let ask = crate::action::Ask::Retry(req);
                            let state = crate::action::do_action(
                                &core,
                                &crate::action::Actor::Person {
                                    device: "app".into(),
                                },
                                crate::action::Action::DocAsk { id: doc.name, ask },
                            )
                            .into_result();
                            let _ = tx.send(state);
                        });
                        Some(rx)
                    } else {
                        let op = json!({"op": "act", "action": "doc_retry", "doc": doc.name, "req_id": req});
                        self.request(&doc.machine, op, Some(super::ACT_WITHIN))
                    };
                    self.sending_in(cell, req, rx);
                }
                Effect::FocusAgent { project } => self.focus_project_main(core, cell, &project),
                Effect::Open(path) => self.open_from_folders(core, cell, path),
                Effect::Diagram(source) => {
                    let colors = super::diagram::colors(&self.pal);
                    if let Err(e) = super::diagram::open(&source, colors.as_deref()) {
                        self.say(format!("{e:#}"));
                    }
                }
                Effect::Shown(act, i) => self.shown_effect(core, cell, act, i),
            }
        }
        dirty
    }
    /// A file chosen in the folder list: text opens in this cell, read by path; a page, a picture or a
    /// PDF opens the way the gallery opens it; anything else says it is not shown here.
    fn open_from_folders(&mut self, core: &Core, cell: u32, path: std::path::PathBuf) {
        let Some(dc) = self.panes.get(&cell).and_then(|p| p.doc.as_ref()) else {
            return;
        };
        if dc.original.is_some() && !self.reader_can_leave(cell) {
            return;
        }
        let dc = self.panes[&cell].doc.as_ref().unwrap();
        let original_path = dc.original.as_ref().map(|o| match o {
            Original::Text(r, ..) => r.source_path(),
            Original::Media { source, .. } => std::path::Path::new(source.path()),
        });
        if original_path == Some(path.as_path()) {
            self.return_to_document(cell);
            return;
        }
        let local = dc.doc.machine.is_empty();
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let native = crate::docs::shows_natively(&path.to_string_lossy());
        if !local && !native {
            if let Some(r) = self.navigator_in(cell) {
                r.say("Only text and Markdown open from folders of another computer");
            }
            return;
        }
        let classify = local
            && (!native
                || path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("html")));
        let source = if classify {
            let file = match core.local_preview(&path) {
                Ok(f) => f,
                Err(e) => {
                    if let Some(r) = self.navigator_in(cell) {
                        r.say(&format!("{e:#}"));
                    }
                    return;
                }
            };
            if matches!(file.kind, "image" | "page" | "pdf") {
                Some(super::media::Source::File(file))
            } else if native {
                None
            } else {
                if let Some(r) = self.navigator_in(cell) {
                    r.say("This file is not a supported preview");
                }
                return;
            }
        } else {
            None
        };
        let fallback = source.as_ref().is_some_and(|s| {
            s.kind() == "page" && (!self.gfx.pictures() || super::page::browser().is_none())
        });
        let source = if fallback { None } else { source };
        let saved = self.media_view(cell);
        self.retire_media_input(cell);
        let size = self.panes[&cell].inner;
        let dc = self.panes.get_mut(&cell).unwrap().doc.as_mut().unwrap();
        dc.size = (size.width.max(1), size.height.max(1));
        let info = dc.reader.as_ref().map(Reader::source_info);
        let mut next = Reader::new(
            DocInfo {
                path: if source.is_some() {
                    String::new()
                } else {
                    path.to_string_lossy().into_owned()
                },
                name: name.clone(),
                project: info.as_ref().and_then(|i| i.project.clone()),
                host: info.map_or_else(String::new, |i| i.host),
                converted: false,
            },
            style_for(&dc.look),
            dc.size.0,
            dc.size.1,
        );
        let old_body = std::mem::replace(&mut dc.body, Body::Text);
        if let Some(mut previous) = dc.reader.take() {
            next.take_navigation(&mut previous);
            if dc.original.is_none() {
                dc.original = Some(match old_body {
                    Body::Text => {
                        Original::Text(Box::new(previous), dc.title.clone(), dc.stamp.clone())
                    }
                    Body::Media { source, .. } => Original::Media {
                        source,
                        title: dc.title.clone(),
                        view: saved,
                    },
                });
            }
        }
        if next.folder().as_os_str().is_empty() {
            let folder = path
                .parent()
                .unwrap_or(std::path::Path::new("/"))
                .to_path_buf();
            if local {
                next.set_folder(folder);
            } else {
                next.remote_folder(folder);
            }
        }
        if next.overlaid() {
            next.show_folders(false);
        }
        dc.generation += 1;
        if let Some(source) = source {
            next.external_content(true);
            dc.body = Body::Media {
                source: Box::new(source),
                generation: dc.generation,
                view: None,
            };
        } else {
            next.set_ask_unavailable(Some(UNSHOWN));
            next.say(if fallback {
                "Rendered preview unavailable; showing source"
            } else {
                "Opening the file…"
            });
        }
        next.set_return(dc.original.as_ref().map(|o| o.title().into()));
        dc.reader = Some(next);
        dc.title = name;
        dc.stamp = None;
        dc.fetching = None;

        dc.pressing = false;
        dc.focus_request = None;
        dc.next_fetch = Instant::now();
        self.clicks = None;
        self.stamp(cell);
    }
    pub(super) fn return_to_document(&mut self, cell: u32) -> bool {
        if self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .is_none_or(|d| d.original.is_none())
            || !self.reader_can_leave(cell)
        {
            return false;
        }
        self.retire_media_input(cell);
        let dc = self.panes.get_mut(&cell).unwrap().doc.as_mut().unwrap();
        let original = dc.original.take().unwrap();
        dc.generation += 1;
        let (mut reader, title, stamp, body) = match original {
            Original::Text(r, title, stamp) => (*r, title, stamp, Body::Text),
            Original::Media {
                source,
                title,
                view,
            } => {
                let mut r = Reader::new(
                    DocInfo {
                        path: String::new(),
                        name: title.clone(),
                        project: None,
                        host: String::new(),
                        converted: false,
                    },
                    style_for(&dc.look),
                    dc.size.0,
                    dc.size.1,
                );
                r.external_content(true);
                (
                    r,
                    title,
                    None,
                    Body::Media {
                        source,
                        generation: dc.generation,
                        view: Some(view),
                    },
                )
            }
        };
        if let Some(mut visible) = dc.reader.take() {
            reader.take_navigation(&mut visible);
        }
        reader.resize(dc.size.0, dc.size.1);
        reader.set_style(style_for(&dc.look));
        reader.set_return(None);
        dc.body = body;
        dc.reader = Some(reader);
        dc.title = title;
        dc.stamp = stamp;
        dc.synced = false;
        dc.fetching = None;

        dc.pressing = false;
        dc.focus_request = None;
        dc.next_fetch = Instant::now();
        true
    }
    pub(super) fn browse_card(&mut self, cell: u32) {
        let Some(row) = self.card_row(cell).cloned() else {
            return;
        };
        let view = self.media_view(cell);
        self.retire_media_input(cell);
        let id = Id::new(&row.machine, &row.id);
        let mut dc = DocCell::new(id, row.title.clone(), &self.pal);
        let size = self.panes[&cell].inner;
        dc.size = (size.width, size.height);
        dc.generation = 1;
        let mut r = Reader::new(
            DocInfo {
                path: String::new(),
                name: row.title.clone(),
                project: Some(row.project.clone()),
                host: String::new(),
                converted: false,
            },
            style_for(&self.pal),
            size.width,
            size.height,
        );
        let folder = std::path::Path::new(&row.path)
            .parent()
            .unwrap_or(std::path::Path::new("/"))
            .to_path_buf();
        if row.machine.is_empty() {
            r.set_folder(folder);
        } else {
            r.remote_folder(folder);
        }
        r.external_content(true);
        r.show_folders(true);
        dc.reader = Some(r);
        dc.body = Body::Media {
            source: Box::new(super::media::Source::Shown(row)),
            generation: 1,
            view: Some(view),
        };
        let pane = self.panes.get_mut(&cell).unwrap();
        pane.card = None;
        pane.doc = Some(dc);
        self.stamp(cell);
    }
    fn sending_in(&mut self, cell: u32, req: String, rx: Option<mpsc::Receiver<Result<Value>>>) {
        match (rx, self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut())) {
            (Some(rx), Some(dc)) => {
                let path = dc
                    .reader
                    .as_ref()
                    .map(|r| r.source_path().to_string_lossy().into_owned())
                    .unwrap_or_default();
                dc.sending.push((req, path, rx));
            }
            _ => {
                if let Some(r) = self.reader_in(cell) {
                    r.ask_done(&req, Err("not sent: the computer is not reachable".into()));
                }
            }
        }
    }
    /// The `a` key of the reader: the agent that showed the document, else the project's main.
    fn focus_project_main(&mut self, core: &Core, cell: u32, project: &str) {
        let Some(doc) = self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .map(|d| d.doc.clone())
        else {
            return;
        };
        let by = self
            .doc_row_in(cell)
            .and_then(|d| d.by.clone())
            .map(|b| Id::new(&doc.machine, &b));
        if let Some(id) = by.filter(|b| self.agents.iter().any(|a| &a.id() == b)) {
            self.show_agent_beside_doc(&id);
            return;
        }
        let request = crate::id();
        if let Some(d) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()) {
            d.focus_request = Some(request.clone());
        }
        let req = json!({"op":"act","action":"project_main_get","project":project});
        let rx = if doc.machine.is_empty() {
            let (tx, rx) = mpsc::channel();
            let core = core.clone();
            let actor = self.actor.clone();
            std::thread::spawn(move || {
                let _ = tx.send(crate::bridge::act_as(&core, &actor, &req));
            });
            Some(rx)
        } else {
            self.request(&doc.machine, req, Some(super::ACT_WITHIN))
        };
        if let Some(rx) = rx {
            self.tasks
                .push((rx, super::Task::FocusMain(cell, doc, request)));
        } else {
            self.say("Project main unavailable");
        }
    }

    /// Follow the normal sidebar navigation: preserve the document and any existing agent cell.
    pub(super) fn show_agent_beside_doc(&mut self, id: &Id) {
        self.open_agent(id);
    }

    /// A key for the document in the focused cell. False closes the cell (the reader said so).
    pub(super) fn doc_key(&mut self, core: &Core, k: KeyEvent) {
        let cell = self.focused();
        if self.live_typing(cell) && self.navigator_in(cell).is_none_or(|r| !r.popup_open()) {
            return self.live_key(cell, &k);
        }
        if self.active_media(cell).is_some()
            && self.navigator_in(cell).is_none_or(|r| !r.navigation_keys())
        {
            if self.pdf_key(core, cell, &k) {
                return;
            }
            let how = match k.code {
                KeyCode::Up => Some(super::gfx::Scroll::Rows(-3)),
                KeyCode::Down => Some(super::gfx::Scroll::Rows(3)),
                KeyCode::PageUp => Some(super::gfx::Scroll::Pages(-1)),
                KeyCode::PageDown | KeyCode::Char(' ') => Some(super::gfx::Scroll::Pages(1)),
                KeyCode::Home => Some(super::gfx::Scroll::Top),
                KeyCode::End => Some(super::gfx::Scroll::Bottom),
                _ => None,
            };
            if let Some(how) = how {
                if !self.live_scroll(cell, how) {
                    self.scroll_page(cell, how);
                }
                return;
            }
            if k.code == KeyCode::Enter
                && self
                    .active_media(cell)
                    .is_some_and(|(_, s)| s.kind() == "page")
            {
                self.use_page_here(core, cell);
                return;
            }
        }
        if self.memory_key(cell, k) {
            return;
        }
        let before = self.navigator_in(cell).and_then(|r| r.side_list());
        let more = self.navigator_in(cell).is_none_or(|r| r.key(k));
        // A file opened from a narrow cell's list covers the list itself: that is not the person's choice.
        let opened = self.navigator_in(cell).is_some_and(|r| r.has_effects());
        let after = self.navigator_in(cell).and_then(|r| r.side_list());
        if before != after {
            self.retire_media_input(cell);
        }
        if before != after
            && !opened
            && let Some(dc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut())
        {
            dc.list = Some(after);
        }
        self.reader_effects(core, cell);
        if !more {
            self.close_pane(cell);
        }
    }
    /// Pasted text: typed into the reader (its question box takes it) one character at a time.
    pub(super) fn doc_paste(&mut self, core: &Core, text: &str) {
        let cell = self.focused();
        if self.live_typing(cell) {
            for c in text.chars() {
                self.live_key(
                    cell,
                    &KeyEvent::new(
                        if c == '\n' {
                            KeyCode::Enter
                        } else {
                            KeyCode::Char(c)
                        },
                        KeyModifiers::NONE,
                    ),
                );
            }
            return;
        }
        for c in text.chars() {
            let code = if c == '\n' || c == '\r' {
                KeyCode::Enter
            } else {
                KeyCode::Char(c)
            };
            if let Some(r) = self.reader_in(cell) {
                r.key(KeyEvent::new(code, KeyModifiers::NONE));
            }
        }
        self.reader_effects(core, cell);
    }
    /// Whether the cell's point (row, column) is past the text of its row in the document.
    pub(super) fn doc_empty_spot(&mut self, cell: u32, at: term::Cell) -> bool {
        let Some(reader) = self.reader_in(cell) else {
            return false;
        };
        // A row of the side list is the whole row's width: past its name is still the entry.
        if reader.in_side(at.1, at.0) {
            return false;
        }
        let rows = term::parse_capture(&reader.draw().join("\n"));
        rows.get(at.0 as usize)
            .and_then(term::text_span)
            .is_none_or(|(_, end)| at.1 as usize > end)
    }
    /// The mouse over a document cell, in the reader's own cells (row 0 is its header).
    pub(super) fn doc_mouse(&mut self, core: &Core, cell: u32, m: MouseEvent) {
        let Some(inner) = self.panes.get(&cell).map(|p| p.inner) else {
            return;
        };
        let at = MouseEvent {
            column: m.column.saturating_sub(inner.x),
            row: m.row.saturating_sub(inner.y),
            ..m
        };
        let popup = self.navigator_in(cell).is_some_and(|r| r.popup_open());
        let body = self
            .navigator_in(cell)
            .and_then(|r| r.external_content_rect());
        if !popup
            && body.is_some_and(|b| {
                at.column >= b.x
                    && at.column < b.x + b.width
                    && at.row >= b.y
                    && at.row < b.y + b.height
            })
        {
            if let Some(r) = self.navigator_in(cell) {
                r.focus_body();
            }
            match m.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    self.page_click(core, cell, m.column, m.row);
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    let n = if m.kind == MouseEventKind::ScrollUp {
                        -3
                    } else {
                        3
                    };
                    if !self.live_wheel(cell, m.column, m.row, n) {
                        self.scroll_page(cell, super::gfx::Scroll::Rows(n));
                    }
                }
                _ => {}
            }
            return;
        }
        if matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) {
            self.retire_media_input(cell);
        }
        if self.memory_mouse(cell, at.row, at.column, at.kind) {
            return;
        }
        if self.navigator_in(cell).is_some_and(|r| r.popup_open()) {
            let before = self.navigator_in(cell).and_then(|r| r.side_list());
            if let Some(r) = self.navigator_in(cell) {
                r.mouse(at);
            }
            let after = self.navigator_in(cell).and_then(|r| r.side_list());
            if before != after
                && let Some(dc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut())
            {
                dc.list = Some(after);
            }
            self.reader_effects(core, cell);
            return;
        }
        if at.row == 0
            && self
                .panes
                .get(&cell)
                .and_then(|p| p.doc.as_ref())
                .is_some_and(|d| d.memory.is_some())
        {
            return;
        }
        // A click on the title of the side list (Shown | Files) switches the list.
        if at.row <= 1
            && at.kind == MouseEventKind::Down(MouseButton::Left)
            && let Some(r) = self.navigator_in(cell)
            && r.header_click(at.column, at.row)
        {
            let now = r.side_list();
            if let Some(dc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()) {
                dc.list = Some(now);
            }
            self.reader_effects(core, cell);
            return;
        }
        // The side list: a click selects, a double-click opens, the wheel scrolls it.
        if let Some(i) = self
            .navigator_in(cell)
            .and_then(|r| r.side_hit(at.column, at.row))
            .filter(|_| {
                self.navigator_in(cell)
                    .is_some_and(|r| r.side_list().is_some())
            })
        {
            match at.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    if let Some(r) = self.navigator_in(cell) {
                        r.side_select(i);
                        r.side_activate();
                    }
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    if let Some(r) = self.navigator_in(cell) {
                        r.mouse(at);
                    }
                }
                _ => {}
            }
            self.reader_effects(core, cell);
            return;
        }
        // A press on the blank of the side list under its rows is not the document's.
        if at.kind == MouseEventKind::Down(MouseButton::Left)
            && self
                .navigator_in(cell)
                .is_some_and(|r| r.in_side(at.column, at.row))
        {
            if let Some(r) = self.navigator_in(cell) {
                r.mouse(at);
            }
            self.reader_effects(core, cell);
            return;
        }
        if let Some(r) = self.navigator_in(cell) {
            r.mouse(at);
        }
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(dc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()) {
                    dc.pressing = true;
                }
            }
            // A drag that ended is copied, as a drag in any cell is.
            MouseEventKind::Up(MouseButton::Left) => {
                let pressed = self
                    .panes
                    .get_mut(&cell)
                    .and_then(|p| p.doc.as_mut())
                    .is_some_and(|dc| std::mem::take(&mut dc.pressing));
                if pressed
                    && let Some(text) = self.navigator_in(cell).and_then(|r| r.selected_text())
                {
                    let n = text.chars().count();
                    if !text.is_empty() {
                        let way = crate::view::copy(&text, false);
                        self.say(match way {
                            mdv::view::CopyOutcome::Failed(why) => format!("Copy failed: {why}"),
                            mdv::view::CopyOutcome::Copied => format!("Copied {n} characters"),
                            mdv::view::CopyOutcome::SentToTerminal => {
                                format!("Sent {n} characters to terminal clipboard (unconfirmed)")
                            }
                        });
                    }
                }
            }
            _ => {}
        }
        self.reader_effects(core, cell);
    }

    /// Draw a document cell: the reader's rows in the app's cells.
    pub(super) fn render_doc(&mut self, f: &mut Frame, id: u32, r: Rect) {
        let p = self.pal;
        let focused = id == self.focused() && !self.in_sidebar && self.modal.is_none();
        self.ensure_listing_reader(id, r.width, r.height);
        self.refresh_shown(id);
        if self
            .panes
            .get(&id)
            .and_then(|p| p.doc.as_ref())
            .is_some_and(|dc| dc.size != (r.width, r.height))
        {
            self.retire_media_input(id);
        }
        let Some(dc) = self.panes.get_mut(&id).and_then(|p| p.doc.as_mut()) else {
            return;
        };
        let Some(reader) = dc.reader.as_mut() else {
            let note = dc.note.clone();
            self.center(f, r, vec![Line::from(note)]);
            return;
        };
        if dc.size != (r.width, r.height) {
            dc.size = (r.width, r.height);
            reader.resize(r.width, r.height);
        }
        let media_body = !matches!(dc.body, Body::Text);
        let colors = super::diagram::colors(&p);
        let keys = if media_body {
            Default::default()
        } else {
            self.diagrams.prepare(reader, &self.gfx, colors.as_deref())
        };
        let mut display = reader.draw();
        if dc.memory.is_some() && !display.is_empty() {
            display[0] = format!("{} · Read-only", dc.title);
            if reader.cursor().is_none()
                && let Some(last) = display.last_mut()
            {
                *last = "[Links] [Files] [Notes] [Back] · l / t / n / Backspace".into();
            }
        }
        let rows = term::parse_capture(&display.join("\n"));
        let cursor = reader.cursor();
        // The page: cream, or the theme's own ground (`[reader] paper`).
        let (page_bg, page_fg) = crate::theme::reader_colors(&p);
        let buf = f.buffer_mut();
        for y in r.y..r.y + r.height {
            for x in r.x..r.x + r.width {
                buf[(x, y)].reset();
                buf[(x, y)].set_style(Tui::default().fg(page_fg).bg(page_bg));
            }
        }
        for (i, row) in rows.iter().take(r.height as usize).enumerate() {
            let y = r.y + i as u16;
            let mut x = r.x;
            for (text, style) in row {
                if x >= r.x + r.width {
                    break;
                }
                let style = Tui {
                    fg: Some(style.fg.filter(|c| *c != Color::Reset).unwrap_or(page_fg)),
                    bg: Some(style.bg.filter(|c| *c != Color::Reset).unwrap_or(page_bg)),
                    ..*style
                };
                let (nx, _) = buf.set_stringn(x, y, text, (r.x + r.width - x) as usize, style);
                x = nx;
            }
        }
        if media_body {
            let body = reader.external_content_rect();
            if let Some(body) = body {
                let rect = Rect::new(r.x + body.x, r.y + body.y, body.width, body.height);
                self.render_preview(f, id, rect);
            }
            return;
        }
        // The diagrams' rows show the terminal's picture under them: no text, no ground.
        for at in self
            .diagrams
            .place(reader, &keys, id, r, &self.gfx, &mut self.want_pics)
        {
            f.render_widget(ratatui::widgets::Clear, at);
        }
        if focused
            && let Some((cx, cy)) = cursor
            && cx < r.width
            && cy < r.height
        {
            f.set_cursor_position((r.x + cx, r.y + cy));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{app_with, doc_row, idle_core};
    use super::*;

    fn review_browsed_reader() -> (tempfile::TempDir, Core, App, u32) {
        let (state, core) = idle_core();
        let mut app = app_with(&["a"]);
        app.docs = [
            ("original", "/fixture/original.md"),
            ("browsed", "/fixture/browsed.md"),
            ("third", "/fixture/third.md"),
        ]
        .into_iter()
        .map(|(id, path)| {
            let mut row = doc_row(id, "a", true);
            row.path = path.into();
            row
        })
        .collect();
        let cell = app.focused();
        let original = app.docs[0].clone();
        app.put_doc(cell, &original);
        app.panes.get_mut(&cell).unwrap().inner = Rect::new(0, 0, 100, 20);
        app.apply_doc(
            cell,
            Ok(json!({"ok":true,"path":original.path,"text":"# Original\n","threads":[]})),
        );
        app.open_from_folders(&core, cell, "/fixture/browsed.md".into());
        app.apply_doc(
            cell,
            Ok(json!({"ok":true,"path":"/fixture/browsed.md","text":"# Browsed\n","threads":[]})),
        );
        (state, core, app, cell)
    }

    #[test]
    fn browse_png_preserves_original_reader_and_shown_store() {
        use ratatui::{Terminal, backend::TestBackend};
        fn capture(app: &mut App, cell: u32, stage: &str, png: &[u8]) {
            let out = std::env::var_os("PCTL_BROWSE_CAPTURE").map(std::path::PathBuf::from);
            let rect = app.panes[&cell].inner;
            let mut terminal = Terminal::new(TestBackend::new(rect.width, rect.height)).unwrap();
            app.want_pics.clear();
            terminal.draw(|f| app.render_doc(f, cell, rect)).unwrap();
            let Some(out) = out else {
                return;
            };
            std::fs::create_dir_all(&out).unwrap();
            let b = terminal.backend().buffer();
            let cells=b.content.iter().map(|c|json!({"text":c.symbol(),"fg":format!("{:?}",c.fg),"bg":format!("{:?}",c.bg),"reversed":c.modifier.contains(ratatui::style::Modifier::REVERSED)})).collect::<Vec<_>>();
            let placements = app
                .want_pics
                .iter()
                .map(|(_, _, r, _)| json!({"x":r.x,"y":r.y,"width":r.width,"height":r.height}))
                .collect::<Vec<_>>();
            std::fs::write(out.join(format!("{}x{}-{stage}.json",rect.width,rect.height)),serde_json::to_vec_pretty(&json!({"width":rect.width,"height":rect.height,"cells":cells,"placements":placements,"png":super::term::base64(png)})).unwrap()).unwrap();
        }
        for (width, height, dark) in [
            (120, 30, false),
            (120, 30, true),
            (80, 24, false),
            (80, 24, true),
            (40, 24, false),
            (40, 24, true),
        ] {
            let (state, core) = idle_core();
            let mut app = app_with(&["a"]);
            app.pal = if dark {
                crate::theme::ThemeName::Nebula.palette()
            } else {
                crate::theme::ThemeName::Classic.palette()
            };
            let cell = app.focused();
            let mut registry = core.registry().unwrap();
            registry.projects.push(crate::Project {
                id: "p".into(),
                name: "p".into(),
                root: state.path().to_string_lossy().into_owned(),
                main_agent_id: None,
                extra: Default::default(),
            });
            core.save(&registry).unwrap();
            let text=format!("# Original\n\n{}",(0..60).map(|i|format!("Paragraph {i}. Keep the original selection, reading position and unfinished question.\n\n")).collect::<String>());
            let file = state.path().join("original.md");
            std::fs::write(&file, &text).unwrap();
            let shown = core.doc_show(&file, None, None, Some("p"), None).unwrap();
            let mut row = doc_row(&shown.id, "a", false);
            row.path = shown.path.clone();
            app.docs = vec![row.clone()];
            app.put_doc(cell, &row);
            app.panes.get_mut(&cell).unwrap().inner = Rect::new(0, 0, width, height);
            app.apply_doc(
                cell,
                Ok(json!({"ok":true,"path":row.path,"text":text,"threads":[]})),
            );
            let r = app.reader_in(cell).unwrap();
            r.key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
            let rows = term::parse_capture(&r.draw().join("\n"));
            let (y, x) = rows
                .iter()
                .enumerate()
                .find_map(|(y, row)| {
                    let t = row.iter().map(|(s, _)| s.as_str()).collect::<String>();
                    t.find("Paragraph").map(|x| (y as u16, x as u16))
                })
                .unwrap();
            r.mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            });
            r.mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: x + 9,
                row: y,
                modifiers: KeyModifiers::NONE,
            });
            let at = r.position();
            let selected = r.selected_text();
            assert!(r.top() > 0);
            assert!(selected.as_ref().is_some_and(|s| !s.is_empty()));
            assert!(r.header_click(width - 1, 0));
            for c in "draft sentinel".chars() {
                r.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            }
            assert!(r.typing());
            let before = std::fs::read(core.state.join("docs.json")).unwrap();
            let shown_before = app.docs.len();
            let png = state.path().join("preview.png");
            let bytes = include_bytes!("../../tests/fixtures/browse-preview.png");
            std::fs::write(&png, bytes).unwrap();
            capture(
                &mut app,
                cell,
                if dark {
                    "dark-original"
                } else {
                    "light-original"
                },
                bytes,
            );
            app.navigator_in(cell).unwrap().show_folders(true);
            app.open_from_folders(&core, cell, png);
            assert_eq!(
                std::fs::read(core.state.join("docs.json")).unwrap(),
                before,
                "preview must not register or mutate shown records"
            );
            assert_eq!(app.docs.len(), shown_before);
            assert!(
                app.reader_in(cell).is_none(),
                "media has no active text source"
            );
            app.gfx.caps.graphics_kitty = true;
            app.gfx.capture = Some(vec![]);
            for _ in 0..100 {
                app.drive_pictures(&core);
                let key = app.preview_key(cell).unwrap();
                if matches!(
                    app.pics.get(&key).map(|h| &h.pic),
                    Some(super::super::gfx::Pic::Ready { .. })
                ) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            capture(
                &mut app,
                cell,
                if dark { "dark-png" } else { "light-png" },
                bytes,
            );
            assert!(
                !app.want_pics.is_empty(),
                "existing graphics loader places the actual PNG in the same body"
            );
            assert!(app.return_to_document(cell));
            let r = app.reader_in(cell).unwrap();
            assert_eq!(r.source_path(), std::path::Path::new(&shown.path));
            assert_eq!(r.position(), at);
            assert_eq!(r.selected_text(), selected);
            assert!(r.typing());
            assert!(r.draw().join("\n").contains("draft sentinel"));
            capture(
                &mut app,
                cell,
                if dark { "dark-return" } else { "light-return" },
                bytes,
            );
            assert_eq!(std::fs::read(core.state.join("docs.json")).unwrap(), before);
        }
    }

    fn registered_media_fixture(
        name: &str,
        bytes: &[u8],
    ) -> (tempfile::TempDir, Core, App, u32, crate::docs::Doc) {
        let (state, core) = idle_core();
        let mut registry = core.registry().unwrap();
        registry.projects.push(crate::Project {
            id: "p".into(),
            name: "p".into(),
            root: state.path().to_string_lossy().into_owned(),
            main_agent_id: None,
            extra: Default::default(),
        });
        core.save(&registry).unwrap();
        let file = state.path().join(name);
        std::fs::write(&file, bytes).unwrap();
        let shown = core.doc_show(&file, None, None, Some("p"), None).unwrap();
        let mut app = app_with(&["a"]);
        app.docs = super::super::docs::parse("", &json!({"docs":[shown]}));
        let cell = app.focused();
        app.panes.get_mut(&cell).unwrap().inner = Rect::new(0, 0, 120, 24);
        if shown.kind == "document" {
            let row = app.docs[0].clone();
            assert!(app.put_doc(cell, &row));
        } else {
            assert!(app.put_card(cell, &Id::new("", &shown.id)));
        }
        app.gfx.capture = Some(vec![]);
        (state, core, app, cell, shown)
    }

    #[test]
    fn native_media_browse_survives_owner_layout_reconciliation() {
        for (name, bytes) in [
            (
                "origin.html",
                b"<!doctype html><h1>Original</h1>".as_slice(),
            ),
            (
                "origin.png",
                include_bytes!("../../tests/fixtures/browse-preview.png").as_slice(),
            ),
        ] {
            for preview in [None, Some("preview.png"), Some("preview.md")] {
                let (state, core, mut app, cell, shown) = registered_media_fixture(name, bytes);
                let project = Id::new("", "p");
                app.tabs.get_mut(&project).unwrap().settled = true;
                let initial = app.layout_doc(&project).unwrap();
                let seeded = core.layout_put("p", 0, &initial, "seed").unwrap();
                let seq = seeded["seq"].as_u64().unwrap();
                app.shared.insert(
                    project.clone(),
                    super::super::shared::Shared::at(seq, &initial),
                );
                app.browse_card(cell);
                if name.ends_with(".html")
                    && let Body::Media { view, .. } =
                        &mut app.panes.get_mut(&cell).unwrap().doc.as_mut().unwrap().body
                {
                    let mut saved = super::super::gfx::SavedView::default();
                    saved.scroll = super::super::gfx::PageScroll::Css(203.5);
                    *view = Some(saved);
                }
                if let Some(preview) = preview {
                    let file = state.path().join(preview);
                    let content: &[u8] = if preview.ends_with(".png") {
                        include_bytes!("../../tests/fixtures/browse-preview.png")
                    } else {
                        b"# Browsed Markdown\n\nVisible preview body.\n"
                    };
                    std::fs::write(&file, content).unwrap();
                    app.open_from_folders(&core, cell, file);
                }
                let folder = app.navigator_in(cell).unwrap().folder().to_path_buf();
                let listing = app.navigator_in(cell).unwrap().side_list();
                let generation = app.panes[&cell].doc.as_ref().unwrap().generation;
                let path = app.panes[&cell]
                    .doc
                    .as_ref()
                    .unwrap()
                    .browsed_path()
                    .map(std::path::Path::to_path_buf);
                app.sync_layouts(&core);
                app.sync_layouts(&core);
                let published = core.layout_get("p", 0).unwrap();
                let renamed = core.layout_apply("p", &[json!({
                    "id":"other-rename", "actor":"person", "device":"other", "base":published["seq"],
                    "kind":"tab.rename", "args":{"tab":initial["tabs"][0]["id"],"name":"Renamed"}
                })], false).unwrap();
                assert!(
                    renamed["results"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|r| r["outcome"] == "applied")
                );
                let owner = core.layout_auto("p", None).unwrap();
                app.layout_seen
                    .insert(project.clone(), owner["seq"].as_u64().unwrap());
                app.sync_layouts(&core);
                app.sync_layouts(&core);
                let reader = app.navigator_in(cell).unwrap_or_else(|| {
                    panic!("owner reconciliation discarded {name} Browse navigator at {preview:?}")
                });
                assert_eq!(reader.folder(), folder);
                assert_eq!(reader.side_list(), listing);
                assert_eq!(
                    app.panes[&cell].doc.as_ref().unwrap().generation,
                    generation
                );
                assert_eq!(
                    app.panes[&cell].doc.as_ref().unwrap().browsed_path(),
                    path.as_deref()
                );
                assert!(
                    app.panes[&cell].card.is_none(),
                    "the local reader remains active"
                );
                assert!(app.doc_in_cell(&Id::new("", &shown.id)));
                assert_eq!(app.tabs[&project].list[0].name, "Renamed");
                let stored = core.layout_get("p", 0).unwrap();
                let wire = app.layout_doc(&project).unwrap();
                assert_eq!(wire["tabs"][0]["tree"]["card"]["id"], shown.id);
                assert!(wire["tabs"][0]["tree"].get("doc").is_none());
                assert!(
                    super::super::ops::diff(&stored["doc"], &wire).is_empty(),
                    "polling must not republish the local navigator"
                );
                let log = core.layout_since("p", seq).unwrap();
                assert!(
                    log["ops"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|o| o["kind"] != "tab.set" && o["kind"] != "auto.reform_doc"),
                    "{log}"
                );
                let mut fresh = super::super::tests::app_with(&[]);
                fresh.docs = app.docs.clone();
                fresh.adopt_layout(&project, &stored["doc"]);
                assert!(
                    fresh.tabs[&project]
                        .cells()
                        .iter()
                        .any(|c| fresh.panes[c].card == Some(Id::new("", &shown.id)))
                );
                if preview.is_some() {
                    assert!(app.return_to_document(cell));
                    if name.ends_with(".html") {
                        assert_eq!(
                            app.media_view(cell).scroll,
                            super::super::gfx::PageScroll::Css(203.5)
                        );
                    }
                    assert_eq!(app.panes[&cell].doc.as_ref().unwrap().title, shown.title);
                }
            }
        }
    }

    #[test]
    fn native_browse_reuse_requires_same_owner_document_and_form() {
        for replacement in [
            "other-document",
            "other-owner",
            "text",
            "agent",
            "gallery",
            "empty",
        ] {
            let (_state, _core, mut app, cell, shown) =
                registered_media_fixture("origin.html", b"<!doctype html><h1>Original</h1>");
            let project = Id::new("", "p");
            app.machines
                .push(super::super::machines::Mach::for_test("other", "host-b"));
            app.browse_card(cell);
            let mut layout = app.layout_doc(&project).unwrap();
            let mut leaf = json!({"cell":app.panes[&cell].cid});
            match replacement {
                "other-document" => leaf["card"] = json!({"machine":"", "id":"different"}),
                "other-owner" => leaf["card"] = json!({"machine":"other", "id":shown.id}),
                "text" => leaf["doc"] = json!({"machine":"", "id":shown.id}),
                "agent" => {
                    leaf["machine"] = json!("");
                    leaf["agent"] = json!("a");
                }
                "gallery" => leaf["gallery"] = json!({"machine":"", "project":"p"}),
                _ => {}
            }
            layout["tabs"][0]["tree"] = leaf;
            app.adopt_layout(&project, &layout);
            let pane = &app.panes[&cell];
            assert!(
                pane.doc.as_ref().is_none_or(|d| d.generation == 0),
                "{replacement} retained the media host"
            );
            if replacement == "other-owner" {
                assert_eq!(pane.card, Some(Id::new("other", &shown.id)));
            }
            if replacement == "other-document" {
                assert_eq!(pane.card, Some(Id::new("", "different")));
            }
            if replacement == "agent" {
                assert_eq!(pane.agent, Some(Id::new("", "a")));
            }
        }
    }

    #[test]
    fn native_browse_retains_text_origin_when_previewing_media() {
        let (state, core, mut app, cell, shown) =
            registered_media_fixture("origin.md", b"# Original\n\nOriginal paragraph.\n");
        app.apply_doc(cell, core.doc_get(&shown.id, None, LOCAL_CAP));
        let r = app.reader_in(cell).unwrap();
        assert!(r.header_click(119, 0));
        for c in "draft-sentinel".chars() {
            r.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        let file = state.path().join("preview.png");
        std::fs::write(
            &file,
            include_bytes!("../../tests/fixtures/browse-preview.png"),
        )
        .unwrap();
        app.open_from_folders(&core, cell, file);
        let project = Id::new("", "p");
        let mut layout = app.layout_doc(&project).unwrap();
        assert_eq!(layout["tabs"][0]["tree"]["doc"]["id"], shown.id);
        assert!(layout["tabs"][0]["tree"].get("card").is_none());
        layout["tabs"][0]["name"] = json!("Renamed");
        app.adopt_layout(&project, &layout);
        assert!(app.return_to_document(cell));
        assert!(
            app.reader_in(cell)
                .unwrap()
                .draw()
                .join("\n")
                .contains("draft-sentinel")
        );
    }

    #[test]
    fn native_browse_fix_keeps_real_owner_kind_migration() {
        let (_state, core, mut app, cell, shown) =
            registered_media_fixture("fragment.html", b"<title>Plan</title><h1>Plan</h1>");
        let path = core.state.join("docs.json");
        let mut store: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        store["docs"][0]["kind"] = json!("other");
        std::fs::write(&path, serde_json::to_vec(&store).unwrap()).unwrap();
        let row = app.docs[0].clone();
        assert!(app.put_doc(cell, &row));
        let project = Id::new("", "p");
        let layout = app.layout_doc(&project).unwrap();
        assert_eq!(layout["tabs"][0]["tree"]["doc"]["id"], shown.id);
        core.layout_put("p", 0, &layout, "seed").unwrap();
        core.layout_auto("p", None).unwrap();
        let migrated = core.layout_get("p", 0).unwrap();
        assert_eq!(migrated["doc"]["tabs"][0]["tree"]["card"]["id"], shown.id);
        app.adopt_layout(&project, &migrated["doc"]);
        assert!(app.panes[&cell].doc.is_none());
        assert_eq!(app.panes[&cell].card, Some(Id::new("", &shown.id)));
    }

    fn correction_frame(app: &mut App, cell: u32, width: u16) -> Vec<String> {
        let area = Rect::new(0, 0, width, 24);
        app.panes.get_mut(&cell).unwrap().inner = area;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 24)).unwrap();
        app.want_pics.clear();
        terminal.draw(|f| app.render_doc(f, cell, area)).unwrap();
        (0..24)
            .map(|y| {
                (0..width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    fn correction_loaded_media(app: &mut App, core: &Core, cell: u32) {
        use super::super::gfx::Pic;
        let end = Instant::now() + Duration::from_secs(25);
        loop {
            app.drive_pictures(core);
            let key = app.active_media(cell).unwrap().0;
            match app.pics.get(&key).map(|h| &h.pic) {
                Some(Pic::Ready { .. }) => return,
                Some(Pic::Failed(why)) => panic!("media load: {why}"),
                _ => {}
            }
            assert!(Instant::now() < end, "media load timeout");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    #[ignore = "actual private Chromium renderer; run explicitly"]
    fn review_corrections_loaded_media_cannot_cover_actions_or_their_hits() {
        for action in ["Return", "Browse"] {
            let (state, core, mut app, cell, shown) = registered_media_fixture(
                "origin.md",
                b"# Original\n\nOriginal source paragraph.\n",
            );
            app.apply_doc(cell, core.doc_get(&shown.id, None, LOCAL_CAP));
            app.panes.get_mut(&cell).unwrap().inner.width = 10;
            let file = state.path().join("nearby.html");
            std::fs::write(
                &file,
                "<!doctype html><style>body{margin:0;height:2400px;background:#d3e7df}</style><p>Popup source paragraph</p>",
            )
            .unwrap();
            app.gfx.caps.graphics_kitty = true;
            app.open_from_folders(&core, cell, file);
            correction_frame(&mut app, cell, 10);
            correction_loaded_media(&mut app, &core, cell);
            let key = app.active_media(cell).unwrap().0;
            app.pics
                .get_mut(&key)
                .unwrap()
                .page
                .as_mut()
                .unwrap()
                .scroll = super::super::gfx::PageScroll::Css(203.5);
            correction_frame(&mut app, cell, 10);
            assert!(
                !app.want_pics.is_empty(),
                "the rendered HTML is actually placed before opening Actions"
            );
            app.sync_pictures();
            let click = |app: &mut App, x, y| {
                app.doc_mouse(
                    &core,
                    cell,
                    MouseEvent {
                        kind: MouseEventKind::Down(MouseButton::Left),
                        column: x,
                        row: y,
                        modifiers: KeyModifiers::NONE,
                    },
                )
            };
            click(&mut app, 2, 0);
            let rows = correction_frame(&mut app, cell, 10);
            let y = rows
                .iter()
                .position(|s| s.contains(action))
                .expect("the App composite frame must show the popup action");
            assert!(
                app.want_pics.is_empty(),
                "no media placement covers the popup"
            );
            app.sync_pictures();
            assert_eq!(
                app.media_view(cell).scroll,
                super::super::gfx::PageScroll::Css(203.5)
            );
            click(&mut app, 2, y as u16);
            if action == "Return" {
                assert_eq!(
                    app.reader_in(cell).unwrap().source_path(),
                    std::path::Path::new(&shown.path)
                );
            } else {
                assert_eq!(
                    app.navigator_in(cell).unwrap().side_list(),
                    Some(List::Files)
                );
            }
        }
    }

    #[test]
    fn review_corrections_confirmed_remote_sibling_link_rearms_pending_parent() {
        let (state, core, mut app, cell, _) = registered_media_fixture(
            "origin.png",
            include_bytes!("../../tests/fixtures/browse-preview.png"),
        );
        let parent = state.path().join("a");
        let x = parent.join("x");
        let y = parent.join("y");
        std::fs::create_dir_all(&x).unwrap();
        std::fs::create_dir(&y).unwrap();
        let parent = std::fs::canonicalize(parent).unwrap();
        let x = std::fs::canonicalize(x).unwrap();
        let y = std::fs::canonicalize(y).unwrap();
        std::fs::write(parent.join("parent.md"), "parent").unwrap();
        std::fs::write(y.join("current.md"), "current").unwrap();
        std::os::unix::fs::symlink(&y, x.join("sibling")).unwrap();
        app.browse_card(cell);
        let r = app.navigator_in(cell).unwrap();
        r.remote_folder(x.clone());
        let epoch = r.folder_epoch();
        assert_eq!(r.take_folder_want(), Some(x.clone()));
        assert_eq!(r.take_folder_want(), Some(parent.clone()));
        let (current_tx, current_rx) = mpsc::channel();
        let (old_parent_tx, old_parent_rx) = mpsc::channel();
        app.panes
            .get_mut(&cell)
            .unwrap()
            .doc
            .as_mut()
            .unwrap()
            .folders
            .extend([
                FolderRead {
                    path: x.clone(),
                    epoch,
                    reply: current_rx,
                },
                FolderRead {
                    path: parent.clone(),
                    epoch,
                    reply: old_parent_rx,
                },
            ]);
        let current = core.folder_list(x.to_str().unwrap()).unwrap();
        assert_eq!(current["entries"][0]["link"], y.to_string_lossy().as_ref());
        current_tx.send(Ok(current)).unwrap();
        app.folder_fetch(cell);
        let r = app.navigator_in(cell).unwrap();
        r.side_select(1);
        r.side_activate();
        assert_eq!(r.folder(), x);
        r.side_activate();
        assert_eq!(r.folder(), y);
        let epoch = r.folder_epoch();
        let mut wanted = vec![];
        while let Some(path) = r.take_folder_want() {
            wanted.push(path);
        }
        assert_eq!(
            wanted,
            vec![y.clone(), parent.clone()],
            "a changed epoch must not strand the pending shared parent"
        );
        let (new_parent_tx, new_parent_rx) = mpsc::channel();
        let (new_current_tx, new_current_rx) = mpsc::channel();
        app.panes
            .get_mut(&cell)
            .unwrap()
            .doc
            .as_mut()
            .unwrap()
            .folders
            .extend([
                FolderRead {
                    path: y.clone(),
                    epoch,
                    reply: new_current_rx,
                },
                FolderRead {
                    path: parent.clone(),
                    epoch,
                    reply: new_parent_rx,
                },
            ]);
        new_current_tx
            .send(core.folder_list(y.to_str().unwrap()))
            .unwrap();
        app.folder_fetch(cell);
        assert!(
            old_parent_tx
                .send(core.folder_list(parent.to_str().unwrap()))
                .is_err(),
            "the obsolete receiver is retired"
        );
        new_parent_tx
            .send(core.folder_list(parent.to_str().unwrap()))
            .unwrap();
        app.folder_fetch(cell);
        let frame = app.navigator_in(cell).unwrap().draw().join("\n");
        assert!(frame.contains("current.md") && frame.contains("parent.md"));
    }

    #[test]
    #[ignore = "actual private Chromium renderer; run explicitly"]
    fn review_corrections_drive_render_sync_resize_preserves_css_view() {
        use super::super::gfx::PageScroll;
        assert!(
            super::super::page::browser().is_some(),
            "this explicit renderer regression needs private Chromium"
        );
        let (_state,core,mut app,cell,_)=registered_media_fixture("origin.html",b"<!doctype html><style>body{height:2400px;margin:0;background:linear-gradient(#e8f0de,#c0dbf0)}</style><h1>Resize source paragraph</h1>");
        app.gfx.caps.graphics_kitty = true;
        app.browse_card(cell);
        correction_frame(&mut app, cell, 120);
        correction_loaded_media(&mut app, &core, cell);
        let key = app.active_media(cell).unwrap().0;
        app.pics
            .get_mut(&key)
            .unwrap()
            .page
            .as_mut()
            .unwrap()
            .scroll = PageScroll::Css(203.5);
        correction_frame(&mut app, cell, 120);
        app.sync_pictures();
        assert_eq!(app.media_view(cell).scroll, PageScroll::Css(203.5));
        // Match the production event -> drive -> render -> sync order, including the stale Reader size.
        app.handle(&core, crossterm::event::Event::Resize(40, 24));
        app.drive_pictures(&core);
        correction_frame(&mut app, cell, 40);
        app.sync_pictures();
        assert!(!app.pics.contains_key(&key), "hidden graphics are released");
        assert_eq!(
            app.media_view(cell).scroll,
            PageScroll::Css(203.5),
            "eviction retains the semantic view before the next drive"
        );
        app.doc_mouse(
            &core,
            cell,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 35,
                row: 0,
                modifiers: KeyModifiers::NONE,
            },
        );
        correction_frame(&mut app, cell, 40);
        correction_loaded_media(&mut app, &core, cell);
        assert_eq!(app.media_view(cell).scroll, PageScroll::Css(203.5));
    }

    fn correction_long_folder() -> (tempfile::TempDir, Reader) {
        let root = tempfile::Builder::new()
            .prefix("rb-nav-")
            .tempdir_in("/tmp")
            .unwrap();
        let long = root.path().join("long");
        let short = root.path().join("short");
        std::fs::create_dir(&long).unwrap();
        std::fs::create_dir(&short).unwrap();
        for i in 0..80 {
            std::fs::write(long.join(format!("item{i:02}.md")), "paragraph").unwrap();
        }
        for name in ["a.md", "z.md"] {
            std::fs::write(short.join(name), "paragraph").unwrap();
        }
        let mut r = Reader::new(
            DocInfo {
                path: long.join("item00.md").to_string_lossy().into_owned(),
                name: "Original".into(),
                project: None,
                host: String::new(),
                converted: false,
            },
            mdv::Style::cream(),
            120,
            10,
        );
        r.set_text("# Original\n\nKeep this source.\n", None);
        r.set_folder(long);
        r.show_folders(true);
        r.key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        assert!(r.draw().join("\n").contains("item79.md"));
        (root, r)
    }

    #[test]
    fn review_corrections_breadcrumb_resets_long_folder_cursor_and_scroll() {
        let (root, mut r) = correction_long_folder();
        let x = root.path().to_string_lossy().chars().count() - 1;
        assert!(r.header_click(x as u16, 0));
        assert_eq!(r.folder(), root.path());
        let frame = r.draw().join("\n");
        assert!(
            frame.contains("long/") && frame.contains("short/"),
            "the short folder draws entries after the scrolled long folder"
        );
        r.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            r.folder(),
            root.path().join("long"),
            "the new folder starts at its first entry"
        );
    }

    #[test]
    fn review_corrections_parent_click_resets_long_folder_scroll() {
        let (root, mut r) = correction_long_folder();
        r.mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: 4,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(r.folder(), root.path().join("short"));
        let frame = r.draw().join("\n");
        assert!(
            frame.contains("a.md") && frame.contains("z.md"),
            "Parent navigation resets the current list's scroll"
        );
        r.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            matches!(r.take_effects().as_slice(),[Effect::Open(path)] if path==&root.path().join("short/a.md"))
        );
    }
    #[test]
    #[ignore = "actual private Chromium renderer; run explicitly"]
    fn actual_unregistered_html_body_typing_escape_and_return() {
        use super::super::gfx::Pic;
        let (state, core, mut app, cell, shown) = registered_media_fixture(
            "origin.md",
            b"# Original\n\nThe original paragraph stays available.\n",
        );
        let answer = core.doc_get(&shown.id, None, LOCAL_CAP).unwrap();
        app.apply_doc(cell, Ok(answer));
        let before = std::fs::read(core.state.join("docs.json")).unwrap();
        let file = state.path().join("page.html");
        std::fs::write(&file,"<!doctype html><html><style>body{margin:0;background:#eef2e9;color:#224634;font:24px sans-serif}input{box-sizing:border-box;position:fixed;top:0;left:0;width:100%;height:40px;font:24px sans-serif}main{padding:64px 24px;height:2400px}</style><body><input placeholder='Type here'><main><h1>ACTUAL LOCAL PREVIEW</h1><p>Rendered by the existing native page engine.</p><p>Nonempty source paragraph.</p></main></body></html>").unwrap();
        app.gfx.caps.graphics_kitty = true;
        app.page_live = true;
        app.open_from_folders(&core, cell, file);
        fn draw(app: &mut App, cell: u32) {
            let r = app.panes[&cell].inner;
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(r.width, r.height))
                    .unwrap();
            app.want_pics.clear();
            term.draw(|f| app.render_doc(f, cell, r)).unwrap();
        }
        draw(&mut app, cell);
        let key = app.active_media(cell).unwrap().0;
        let end = Instant::now() + Duration::from_secs(25);
        loop {
            app.drive_pictures(&core);
            match app.pics.get(&key).map(|h| &h.pic) {
                Some(Pic::Ready { .. }) => break,
                Some(Pic::Failed(s)) => panic!("HTML renderer: {s}"),
                _ => {}
            }
            assert!(Instant::now() < end, "HTML renderer timeout");
            std::thread::sleep(Duration::from_millis(10));
        }
        draw(&mut app, cell);
        assert!(!app.want_pics.is_empty());
        let area = app.page_at[&cell];
        app.doc_mouse(
            &core,
            cell,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: area.x + 4,
                row: area.y + 1,
                modifiers: KeyModifiers::NONE,
            },
        );
        let end = Instant::now() + Duration::from_secs(25);
        while app.live_png(cell).is_none() {
            app.drive_live();
            assert!(Instant::now() < end, "live frame timeout");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(app.live_typing(cell));
        assert!(!app.keys_are_commands());
        assert!(app.text_entry_open());
        let first = app.live_png(cell).unwrap().to_vec();
        for c in "Ready".chars() {
            app.doc_key(&core, KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        let end = Instant::now() + Duration::from_secs(10);
        while app.live_png(cell).is_some_and(|p| p == first) {
            app.drive_live();
            assert!(Instant::now() < end, "typing did not change actual frame");
            std::thread::sleep(Duration::from_millis(10));
        }
        if let Some(out) = std::env::var_os("PCTL_BROWSE_CAPTURE").map(std::path::PathBuf::from) {
            std::fs::create_dir_all(&out).unwrap();
            std::fs::write(
                out.join("actual-html-typed.png"),
                app.live_png(cell).unwrap(),
            )
            .unwrap();
        }
        app.doc_key(&core, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.live_typing(cell));
        assert!(app.keys_are_commands());
        assert!(app.reader_in(cell).is_none());
        assert!(app.return_to_document(cell));
        assert!(app.live.is_none());
        assert_eq!(
            app.reader_in(cell).unwrap().source_path(),
            std::path::Path::new(&shown.path)
        );
        assert_eq!(std::fs::read(core.state.join("docs.json")).unwrap(), before);
    }

    #[test]
    #[ignore = "actual private Chromium renderer; run explicitly"]
    fn actual_registered_html_scroll_browse_return_resize_and_close() {
        use super::super::gfx::{PageScroll, Pic};
        let (state, core, mut app, cell, _) = registered_media_fixture(
            "origin.html",
            b"<!doctype html><style>body{margin:0;font:24px sans-serif}section{height:300px;padding:20px;background:#e8f0de}section:nth-child(even){background:#c0dbf0}</style><section>Original paragraph zero</section><section>Original paragraph one</section><section>Original paragraph two</section><section>Original paragraph three</section><section>Original paragraph four</section>",
        );
        app.gfx.caps.graphics_kitty = true;
        app.page_live = true;
        let before = std::fs::read(core.state.join("docs.json")).unwrap();
        fn draw(app: &mut App, cell: u32, core: &Core) {
            let r = app.panes[&cell].inner;
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(r.width, r.height))
                    .unwrap();
            app.want_pics.clear();
            term.draw(|f| {
                if app.is_doc_cell(cell) {
                    app.render_doc(f, cell, r)
                } else {
                    app.render_card(f, cell, r)
                }
            })
            .unwrap();
            app.drive_pictures(core);
        }
        fn wait(app: &mut App, cell: u32, core: &Core, ready: impl Fn(&App) -> bool) {
            let end = Instant::now() + Duration::from_secs(25);
            while !ready(app) {
                draw(app, cell, core);
                app.drive_live();
                if let Some((key, _)) = app.active_media(cell)
                    && let Some(Pic::Failed(why)) = app.pics.get(&key).map(|h| &h.pic)
                {
                    panic!("HTML renderer: {why}");
                }
                assert!(Instant::now() < end, "actual HTML transition timed out");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        wait(&mut app, cell, &core, |a| {
            a.active_media(cell).is_some_and(|(k, _)| {
                matches!(a.pics.get(&k).map(|h| &h.pic), Some(Pic::Ready { .. }))
            })
        });
        draw(&mut app, cell, &core);
        let r = app.page_at[&cell];
        assert!(app.page_click(&core, cell, r.x + 3, r.y + 3));
        wait(&mut app, cell, &core, |a| a.live_png(cell).is_some());
        assert!(app.live_wheel(cell, r.x + 3, r.y + 3, 20));
        wait(
            &mut app,
            cell,
            &core,
            |a| matches!(a.media_view(cell).scroll, PageScroll::Css(top) if top > 100.0),
        );
        let top = app.media_view(cell).scroll;
        app.browse_card(cell);
        assert!(app.live.is_none());
        let image = state.path().join("nearby.png");
        std::fs::write(
            &image,
            include_bytes!("../../tests/fixtures/browse-preview.png"),
        )
        .unwrap();
        app.open_from_folders(&core, cell, image);
        app.sync_pictures();
        assert!(app.return_to_document(cell));
        app.navigator_in(cell).unwrap().show_folders(false);
        assert_eq!(app.media_view(cell).scroll, top);
        wait(&mut app, cell, &core, |a| {
            a.active_media(cell).is_some_and(|(k, _)| {
                matches!(a.pics.get(&k).map(|h| &h.pic), Some(Pic::Ready { .. }))
            })
        });
        draw(&mut app, cell, &core);
        let r = app.page_at[&cell];
        assert!(app.page_click(&core, cell, r.x + 3, r.y + 3));
        wait(&mut app, cell, &core, |a| a.live_png(cell).is_some());
        assert_eq!(
            app.media_view(cell).scroll,
            top,
            "the real browser reopened at the saved CSS offset"
        );
        if let Some(out) = std::env::var_os("PCTL_BROWSE_CAPTURE").map(std::path::PathBuf::from) {
            std::fs::create_dir_all(&out).unwrap();
            std::fs::write(
                out.join("actual-html-origin-return.png"),
                app.live_png(cell).unwrap(),
            )
            .unwrap();
        }
        app.panes.get_mut(&cell).unwrap().inner.width = 80;
        draw(&mut app, cell, &core);
        assert!(
            app.live.is_none(),
            "resize retires only this live body before it draws"
        );
        let r = app.page_at[&cell];
        assert!(app.page_click(&core, cell, r.x + 3, r.y + 3));
        app.drop_cell(cell);
        assert!(
            app.live.is_none(),
            "closing the host releases its input handle"
        );
        assert_eq!(std::fs::read(core.state.join("docs.json")).unwrap(), before);
    }

    #[test]
    fn registered_media_origin_returns_after_cache_sweep_without_touching_other_views() {
        use super::super::{
            gfx::{Held, MediaKey, PageState, Pic},
            media::Source,
        };
        for (name, bytes) in [
            (
                "origin.png",
                include_bytes!("../../tests/fixtures/browse-preview.png").as_slice(),
            ),
            (
                "origin.html",
                b"<!doctype html><html><body>Original page</body></html>".as_slice(),
            ),
        ] {
            let (state, core, mut app, cell, shown) = registered_media_fixture(name, bytes);
            let key = MediaKey::Shown(Id::new("", &shown.id));
            let scroll = if name.ends_with("html") { 27 } else { 0 };
            app.pics.insert(
                key.clone(),
                Held {
                    stamp: (shown.shown, shown.size, String::new()),
                    pic: Pic::Failed("fixture view only".into()),
                    page: Some(PageState {
                        width: 960,
                        file: None,
                        looked: Instant::now(),
                        scroll: super::super::gfx::PageScroll::Rows(scroll),
                        pdf: None,
                        cut: false,
                        cut_said: false,
                    }),
                },
            );
            let before = std::fs::read(core.state.join("docs.json")).unwrap();
            app.browse_card(cell);
            assert!(app.panes[&cell].card.is_none());
            assert!(app.panes[&cell].doc.is_some());
            assert!(app.reader_in(cell).is_none());
            let text = state.path().join("nearby.md");
            std::fs::write(&text, "# Nearby\n\nA different source.\n").unwrap();
            app.open_from_folders(&core, cell, text.clone());
            assert!(app.reader_in(cell).is_some());
            assert_eq!(app.doc_cell_of(&Id::new("", &shown.id)), Some(cell));
            // A different visible cache entry is not replaced by restoring this source.
            let other = MediaKey::Preview {
                cell: cell + 100,
                generation: 1,
            };
            app.pics.insert(
                other.clone(),
                Held {
                    stamp: (0, 0, String::new()),
                    pic: Pic::Failed("other visible view".into()),
                    page: None,
                },
            );
            app.seen_pics.insert(other.clone());
            app.sync_pictures();
            assert!(!app.pics.contains_key(&key));
            assert!(app.return_to_document(cell));
            assert!(app.reader_in(cell).is_none());
            let (active, source) = app.active_media(cell).unwrap();
            assert_ne!(active, key);
            assert!(matches!(source,Source::Shown(d) if d.id==shown.id));
            assert_eq!(
                app.media_view(cell).scroll,
                super::super::gfx::PageScroll::Rows(scroll)
            );
            assert!(matches!(&app.pics[&other].pic,Pic::Failed(s) if s=="other visible view"));
            assert_eq!(std::fs::read(core.state.join("docs.json")).unwrap(), before);
            assert_eq!(app.docs.len(), 1);
            app.open_doc(&core, &Id::new("", &shown.id));
            assert_eq!(app.doc_cell_of(&Id::new("", &shown.id)), Some(cell));
            assert!(app.panes[&cell].card.is_none());
        }
    }

    #[test]
    fn full_folder_does_not_offer_or_start_the_hidden_html_body() {
        if super::super::page::browser().is_none() {
            return;
        }
        let (_state, core, mut app, cell, _) =
            registered_media_fixture("origin.html", b"<!doctype html><p>Original page</p>");
        app.gfx.caps.graphics_kitty = true;
        app.panes.get_mut(&cell).unwrap().inner.width = 40;
        app.browse_card(cell);
        assert!(!app.media_body_visible(cell));
        app.item_menu(cell, 1, 1);
        assert!(
            matches!(&app.modal, Some(super::super::Modal::Menu {items,..}) if !items.iter().any(|(_,action)| matches!(action,super::super::Act::Item(super::super::ItemAct::Live))))
        );
        app.page_at.insert(cell, Rect::new(0, 1, 40, 20));
        app.use_page_here(&core, cell);
        assert!(
            app.live.is_none(),
            "a stale body action cannot take the folder's input"
        );
    }

    #[test]
    fn media_host_shown_navigation_uses_the_visible_carrier_for_keys_and_mouse() {
        for width in [120, 40] {
            for mouse in [false, true] {
                let (state, core, mut app, cell, original) = registered_media_fixture(
                    "origin.png",
                    include_bytes!("../../tests/fixtures/browse-preview.png"),
                );
                let file = state.path().join("nearby.md");
                std::fs::write(&file, "# Nearby\n\nVisible source paragraph.\n").unwrap();
                let nearby = core
                    .doc_show(&file, Some("Nearby source"), None, Some("p"), None)
                    .unwrap();
                app.docs = super::super::docs::parse("", &json!({"docs":[original, nearby]}));
                app.panes.get_mut(&cell).unwrap().inner.width = width;
                app.browse_card(cell);
                app.navigator_in(cell).unwrap().show_shown(true);
                let mut term =
                    ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 24)).unwrap();
                term.draw(|f| app.render_doc(f, cell, Rect::new(0, 0, width, 24)))
                    .unwrap();
                let row = (0..24)
                    .find(|y| {
                        (0..width)
                            .map(|x| term.backend().buffer()[(x, *y)].symbol())
                            .collect::<String>()
                            .contains("Nearby source")
                    })
                    .unwrap();
                let x = (0..width)
                    .find(|x| term.backend().buffer()[(*x, row)].symbol() == "N")
                    .unwrap();
                if mouse {
                    assert!(app.mouse_in_doc(
                        &core,
                        &MouseEvent {
                            kind: MouseEventKind::Down(MouseButton::Left),
                            column: x,
                            row,
                            modifiers: KeyModifiers::NONE
                        },
                        Some(&super::super::Hit::Pane(cell))
                    ));
                } else {
                    let target = app.navigator_in(cell).unwrap().side_hit(x, row).unwrap();
                    app.doc_key(&core, KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
                    for _ in 0..target {
                        app.doc_key(&core, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
                    }
                    app.doc_key(&core, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                }
                assert_eq!(
                    app.panes[&cell].doc.as_ref().unwrap().doc.name,
                    nearby.id,
                    "Shown opens through the media carrier: width={width}, mouse={mouse}"
                );
                app.apply_doc(cell, core.doc_get(&nearby.id, None, LOCAL_CAP));
                assert!(app.reader_in(cell).is_some());
            }
        }
    }
    #[test]
    fn media_css_offset_survives_promotion_and_cache_sweep() {
        use super::super::gfx::{Held, MediaKey, PageScroll, PageState, Pic};
        let (state, core, mut app, cell, shown) = registered_media_fixture(
            "origin.html",
            b"<!doctype html><html><body>Long page</body></html>",
        );
        let key = MediaKey::Shown(Id::new("", &shown.id));
        app.pics.insert(
            key,
            Held {
                stamp: (0, 0, String::new()),
                pic: Pic::Failed("view fixture".into()),
                page: Some(PageState {
                    width: 960,
                    file: None,
                    looked: Instant::now(),
                    scroll: PageScroll::Css(203.5),
                    pdf: None,
                    cut: false,
                    cut_said: false,
                }),
            },
        );
        app.browse_card(cell);
        let file = state.path().join("other.md");
        std::fs::write(&file, "# Other\n").unwrap();
        app.open_from_folders(&core, cell, file);
        app.sync_pictures();
        assert!(app.return_to_document(cell));
        assert_eq!(app.media_view(cell).scroll, PageScroll::Css(203.5));
        app.stash_doc_pane(cell);
        assert!(
            !app.read_at.contains_key(&Id::new("", &shown.id)),
            "a media origin must not persist a preview text anchor"
        );
    }

    #[test]
    fn late_folder_a_is_rejected_after_a_b_a_while_current_and_parent_complete_independently() {
        let (_state, _core, mut app, cell, _) = registered_media_fixture(
            "origin.png",
            include_bytes!("../../tests/fixtures/browse-preview.png"),
        );
        app.browse_card(cell);
        let r = app.navigator_in(cell).unwrap();
        r.remote_folder("/workspace/a".into());
        let old_epoch = r.folder_epoch();
        r.remote_folder("/workspace/b".into());
        r.remote_folder("/workspace/a".into());
        while r.take_folder_want().is_some() {}
        let epoch = r.folder_epoch();
        let mut replies = vec![];
        for (path, generation) in [
            ("/workspace/a", old_epoch),
            ("/workspace/a", epoch),
            ("/workspace", epoch),
        ] {
            let (tx, reply) = mpsc::channel();
            replies.push(tx);
            app.panes
                .get_mut(&cell)
                .unwrap()
                .doc
                .as_mut()
                .unwrap()
                .folders
                .push(FolderRead {
                    path: path.into(),
                    epoch: generation,
                    reply,
                });
        }
        replies[0]
            .send(Ok(json!({"entries":[{"name":"obsolete.md","dir":false}]})))
            .unwrap();
        replies[1]
            .send(Ok(json!({"entries":[{"name":"current.md","dir":false}]})))
            .unwrap();
        replies[2]
            .send(Err(anyhow::anyhow!("parent denied")))
            .unwrap();
        assert!(app.folder_fetch(cell));
        let frame = app.navigator_in(cell).unwrap().draw().join("\n");
        assert!(frame.contains("current.md"));
        assert!(!frame.contains("obsolete.md"));
        assert!(frame.contains("parent denied"));
        assert!(app.panes[&cell].doc.as_ref().unwrap().folders.is_empty());
    }

    #[test]
    fn preview_generation_rejects_late_a_after_a_b_a() {
        use super::super::gfx::{Held, Pic};
        let (state, core, mut app, cell, _) = registered_media_fixture(
            "origin.png",
            include_bytes!("../../tests/fixtures/browse-preview.png"),
        );
        app.browse_card(cell);
        let a = state.path().join("a.png");
        let b = state.path().join("b.png");
        for f in [&a, &b] {
            std::fs::write(f, include_bytes!("../../tests/fixtures/browse-preview.png")).unwrap();
        }
        app.open_from_folders(&core, cell, a.clone());
        let old = app.preview_key(cell).unwrap();
        let (tx, rx) = mpsc::channel();
        app.pics.insert(
            old.clone(),
            Held {
                stamp: (0, 0, String::new()),
                pic: Pic::Loading(rx),
                page: None,
            },
        );
        app.open_from_folders(&core, cell, b);
        app.open_from_folders(&core, cell, a);
        let current = app.preview_key(cell).unwrap();
        assert_ne!(old, current);
        tx.send(Err(anyhow::anyhow!("obsolete A"))).unwrap();
        app.gfx.caps.graphics_kitty = true;
        app.drive_pictures(&core);
        assert!(
            !matches!(app.pics.get(&current).map(|h|&h.pic),Some(Pic::Failed(s)) if s.contains("obsolete A"))
        );
        assert!(app.active_media(cell).is_some_and(|(_, s)| {
            std::path::Path::new(s.path())
                .file_name()
                .is_some_and(|n| n == "a.png")
        }));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 1)).unwrap();
        terminal
            .draw(|f| app.render_title(f, cell, Rect::new(0, 0, 120, 1), true))
            .unwrap();
        assert!(
            terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect::<String>()
                .contains("a.png")
        );
    }
    #[test]
    fn original_question_ack_while_media_is_active_reaches_the_retained_reader() {
        let (state, core, mut app, cell) = review_browsed_reader();
        assert!(app.return_to_document(cell));
        let r = app.reader_in(cell).unwrap();
        assert!(r.header_click(97, 0));
        for c in "question".chars() {
            r.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        r.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let req = r
            .take_effects()
            .into_iter()
            .find_map(|e| match e {
                Effect::Ask(e) => Some(e.req_id),
                _ => None,
            })
            .unwrap();
        let (tx, rx) = mpsc::channel();
        app.sending_in(cell, req, Some(rx));
        let png = state.path().join("ack.png");
        std::fs::write(
            &png,
            include_bytes!("../../tests/fixtures/browse-preview.png"),
        )
        .unwrap();
        app.open_from_folders(&core, cell, png);
        let key = app.preview_key(cell).unwrap();
        tx.send(Ok(json!({"ok":true,"state":"ACK SENTINEL"})))
            .unwrap();
        app.drive_doc(&core, cell);
        assert_eq!(app.preview_key(cell), Some(key));
        assert!(app.reader_in(cell).is_none());
        assert!(
            app.panes[&cell]
                .doc
                .as_ref()
                .unwrap()
                .original
                .as_ref()
                .unwrap()
                .reader()
                .unwrap()
                .draw()
                .join("\n")
                .contains("ACK SENTINEL")
        );
        assert!(app.return_to_document(cell));
        assert!(
            app.reader_in(cell)
                .unwrap()
                .draw()
                .join("\n")
                .contains("ACK SENTINEL")
        );
    }

    #[test]
    fn remote_folder_media_refuses_before_local_path_validation() {
        let (_state, core, mut app, cell) = review_browsed_reader();
        app.return_to_document(cell);
        app.panes
            .get_mut(&cell)
            .unwrap()
            .doc
            .as_mut()
            .unwrap()
            .doc
            .machine = "remote".into();
        app.open_from_folders(&core, cell, core.state.join("never-read.png"));
        assert!(
            app.navigator_in(cell)
                .unwrap()
                .draw()
                .join("\n")
                .contains("Only text and Markdown")
        );
        assert!(app.active_media(cell).is_none());
    }

    #[test]
    fn review_shown_preserves_an_unfinished_browsed_question() {
        let (_state, core, mut app, cell) = review_browsed_reader();
        let r = app.reader_in(cell).unwrap();
        assert!(r.header_click(97, 0));
        for c in "draft sentinel".chars() {
            r.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.shown_effect(&core, cell, mdv::view::ShownAct::Open, 2);
        assert_eq!(app.panes[&cell].doc.as_ref().unwrap().doc.name, "original");
        let r = app.reader_in(cell).unwrap();
        assert_eq!(r.source_path(), std::path::Path::new("/fixture/browsed.md"));
        assert!(r.typing());
        assert!(r.draw().join("\n").contains("draft sentinel"));
        assert!(
            app.docs[2].new,
            "a blocked navigation does not mark the destination read"
        );
    }

    #[test]
    fn review_sidebar_original_restores_the_retained_destination() {
        let (_state, core, mut app, cell) = review_browsed_reader();
        app.open_doc(&core, &Id::new("", "original"));
        assert_eq!(
            app.reader_in(cell).unwrap().source_path(),
            std::path::Path::new("/fixture/original.md")
        );
        assert!(app.panes[&cell].doc.as_ref().unwrap().original.is_none());
    }

    #[test]
    fn replacement_boundaries_preserve_a_draft_in_the_retained_original() {
        let (_state, _core, mut app, cell) = review_browsed_reader();
        let original = &mut app
            .panes
            .get_mut(&cell)
            .unwrap()
            .doc
            .as_mut()
            .unwrap()
            .original
            .as_mut()
            .unwrap()
            .reader_mut()
            .unwrap();
        original.header_click(97, 0);
        original.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(original.typing());
        let third = app.docs[2].clone();
        assert!(!app.put_doc(cell, &third));
        assert!(!app.put_card(cell, &Id::new("", "card")));
        assert!(!app.fill_viewer(cell, Id::new("", "viewer")));
        assert!(app.return_to_document(cell));
        assert!(app.reader_in(cell).unwrap().typing());
    }

    #[test]
    fn narrow_native_controls_use_the_popup_before_folder_hits_and_composer_input() {
        for (width, height) in [(10, 20), (20, 20), (24, 20), (10, 8), (24, 8)] {
            let (_state, core, mut app, cell) = review_browsed_reader();
            app.panes.get_mut(&cell).unwrap().inner = Rect::new(0, 0, width, height);
            app.panes.get_mut(&cell).unwrap().doc.as_mut().unwrap().size = (width, height);
            app.reader_in(cell).unwrap().resize(width, height);
            let click = |app: &mut App, x, y| {
                app.doc_mouse(
                    &core,
                    cell,
                    MouseEvent {
                        kind: MouseEventKind::Down(MouseButton::Left),
                        column: x,
                        row: y,
                        modifiers: KeyModifiers::NONE,
                    },
                )
            };
            let find = |app: &mut App, label: &str| {
                term::parse_capture(&app.reader_in(cell).unwrap().draw().join("\n"))
                    .iter()
                    .enumerate()
                    .find_map(|(y, row)| {
                        let text = row.iter().map(|(s, _)| s.as_str()).collect::<String>();
                        text.find(label).map(|x| (x as u16 + 1, y as u16))
                    })
            };
            let action = |app: &mut App, label: &str| {
                if let Some((x, y)) = find(app, label) {
                    click(app, x, y);
                    return;
                }
                let (x, y) = find(app, "[Actions]").unwrap();
                click(app, x, y);
                let needle = label.trim_matches(['[', ']']);
                for _ in 0..7 {
                    if find(app, needle).is_some() {
                        break;
                    }
                    app.doc_mouse(
                        &core,
                        cell,
                        MouseEvent {
                            kind: MouseEventKind::ScrollDown,
                            column: 2,
                            row: 2,
                            modifiers: KeyModifiers::NONE,
                        },
                    );
                }
                let (x, y) = find(app, needle).unwrap();
                click(app, x, y);
            };
            action(&mut app, "[Ask]");
            assert!(app.reader_in(cell).unwrap().typing());
            app.reader_in(cell)
                .unwrap()
                .key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            action(&mut app, "[Return]");
            assert_eq!(
                app.reader_in(cell).unwrap().source_path(),
                std::path::Path::new("/fixture/original.md")
            );
            action(&mut app, "[Ask]");
            assert!(app.reader_in(cell).unwrap().typing());
            action(&mut app, "[Browse]");
            assert!(app.reader_in(cell).unwrap().typing());
            assert_eq!(app.reader_in(cell).unwrap().side_list(), Some(List::Files));
        }
    }

    #[test]
    fn unchanged_recovery_clears_only_the_read_failure() {
        for newer_notice in [None, Some("Copied sentinel")] {
            let (_state, _core, mut app, cell) = review_browsed_reader();
            assert!(app.apply_doc(cell, Err(anyhow::anyhow!("READ FAILURE"))));
            if let Some(notice) = newer_notice {
                app.reader_in(cell).unwrap().say(notice);
            }
            let dirty = app.apply_doc(cell, Ok(json!({"unchanged":true})));
            let rows = app.reader_in(cell).unwrap().draw().join("\n");
            assert!(!rows.contains("READ FAILURE"), "{rows}");
            if let Some(notice) = newer_notice {
                assert!(rows.contains(notice));
                assert!(!dirty, "preserved status needs no redraw");
            } else {
                assert!(dirty, "cleared failure needs a redraw");
            }
            assert!(rows.contains("Browsed"));
        }
    }

    #[test]
    fn review_failed_browsed_reads_are_visible_and_keep_return_available() {
        for (answer, expected) in [
            (
                Err(anyhow::anyhow!("stream did not contain valid UTF-8")),
                "UTF-8",
            ),
            (Err(anyhow::anyhow!("No such file")), "No such file"),
            (
                Ok(json!({"ok":false,"error":"Permission denied"})),
                "Permission denied",
            ),
            (Ok(json!({"too_big":9000000,"stamp":"large"})), "too large"),
        ] {
            let (_state, core, mut app, cell) = review_browsed_reader();
            app.open_from_folders(&core, cell, "/fixture/failing.md".into());
            assert!(app.apply_doc(cell, answer));
            let rows = app.reader_in(cell).unwrap().draw().join("\n");
            assert!(rows.contains(expected), "{expected}: {rows}");
            assert!(!rows.contains("Opening the file"));
            assert!(rows.contains("[Return]"));
            let r = app.reader_in(cell).unwrap();
            r.header_click(97, 0);
            assert!(!r.typing(), "failed source must not open an Ask composer");
            app.apply_doc(cell,Ok(json!({"ok":true,"path":"/fixture/failing.md","text":"# Recovered source\n","threads":[]})));
            let rows = app.reader_in(cell).unwrap().draw().join("\n");
            assert!(rows.contains("Recovered source") && !rows.contains("Cannot open"));
            assert!(app.return_to_document(cell));
            assert_eq!(
                app.reader_in(cell).unwrap().source_path(),
                std::path::Path::new("/fixture/original.md")
            );
        }
    }

    #[test]
    fn a_registered_browsed_source_owns_its_question_and_keeps_an_unfinished_draft() {
        for machine in ["", "remote"] {
            let (_state, core) = idle_core();
            let mut app = app_with(&["a"]);
            let mut original = doc_row("original", "a", false);
            original.machine = machine.into();
            original.path = "/fixture/original.md".into();
            let mut other = doc_row("other", "a", false);
            other.machine = machine.into();
            other.path = "/fixture/other.md".into();
            let mut wrong_owner = other.clone();
            wrong_owner.machine = "different-owner".into();
            let mut wrong_project = other.clone();
            wrong_project.project = "different-project".into();
            app.docs = vec![original.clone(), wrong_owner, wrong_project, other];
            let cell = app.focused();
            app.put_doc(cell, &original);
            app.panes.get_mut(&cell).unwrap().inner = Rect::new(0, 0, 100, 20);
            app.apply_doc(
                cell,
                Ok(json!({"ok":true,"path":original.path,"text":"# Original\n","threads":[]})),
            );
            app.open_from_folders(&core, cell, "/fixture/other.md".into());
            app.apply_doc(
                cell,
                Ok(json!({"ok":true,"path":"/fixture/other.md","text":"# Other\n","threads":[]})),
            );
            assert_eq!(
                app.question_doc_in(cell, "/fixture/other.md"),
                Some(Id::new(machine, "other"))
            );
            assert_eq!(app.question_doc_in(cell, "/fixture/unregistered.md"), None);
            let r = app.reader_in(cell).unwrap();
            assert!(r.header_click(97, 0));
            assert!(r.typing());
            r.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
            assert!(!app.return_to_document(cell));
            app.open_from_folders(&core, cell, "/fixture/third.md".into());
            let r = app.reader_in(cell).unwrap();
            assert_eq!(r.source_path(), std::path::Path::new("/fixture/other.md"));
            assert!(r.typing());
            r.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert!(
                matches!(r.take_effects().as_slice(),[Effect::Ask(e)] if e.path=="/fixture/other.md" && e.text=="x")
            );
            assert!(app.return_to_document(cell));
        }
    }

    #[test]
    fn browsing_cancels_obsolete_fetches_and_return_restores_the_original_draft() {
        for machine in ["", "remote"] {
            let (_state, core) = idle_core();
            let mut app = app_with(&["a"]);
            let mut row = doc_row("d1", "a", false);
            row.machine = machine.into();
            app.docs = vec![row.clone()];
            let cell = app.focused();
            app.put_doc(cell, &row);
            app.panes.get_mut(&cell).unwrap().inner = Rect::new(0, 0, 100, 20);
            app.apply_doc(
                cell,
                Ok(json!({"ok":true,"path":"/fixture/original.md",
                "title":"Original","project":"p","text":"# Original\n\nparagraph\n","threads":[]})),
            );
            let r = app.reader_in(cell).unwrap();
            r.mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 2,
                row: 3,
                modifiers: KeyModifiers::NONE,
            });
            r.mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 7,
                row: 3,
                modifiers: KeyModifiers::NONE,
            });
            assert_eq!(r.selected_text().as_deref(), Some("parag"));
            assert!(r.header_click(97, 0));
            assert!(r.typing());
            r.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
            let before = r.draw();
            let (old_tx, old_rx) = mpsc::channel();
            app.panes
                .get_mut(&cell)
                .unwrap()
                .doc
                .as_mut()
                .unwrap()
                .fetching = Some(old_rx);
            app.open_from_folders(&core, cell, "/fixture/other.md".into());
            assert!(!app.reader_in(cell).unwrap().typing());
            assert!(
                !app.reader_in(cell)
                    .unwrap()
                    .draw()
                    .join("\n")
                    .contains("# Original")
            );
            assert!(
                old_tx
                    .send(Ok(json!({"text":"obsolete original"})))
                    .is_err(),
                "the old destination cannot deliver after navigation"
            );
            app.apply_doc(
                cell,
                Ok(json!({"ok":true,"path":"/fixture/other.md","title":"Other",
                "text":"# Other\n","threads":[]})),
            );
            let (browse_tx, browse_rx) = mpsc::channel();
            app.panes
                .get_mut(&cell)
                .unwrap()
                .doc
                .as_mut()
                .unwrap()
                .fetching = Some(browse_rx);
            app.stash_doc_pane(cell);
            assert_eq!(
                app.read_at.get(&Id::new(machine, "d1")),
                app.panes[&cell]
                    .doc
                    .as_ref()
                    .unwrap()
                    .original
                    .as_ref()
                    .unwrap()
                    .reader()
                    .unwrap()
                    .position()
                    .as_ref()
            );
            assert!(app.return_to_document(cell));
            assert!(
                browse_tx
                    .send(Ok(json!({"text":"obsolete other"})))
                    .is_err()
            );
            let r = app.reader_in(cell).unwrap();
            assert_eq!(
                r.source_path(),
                std::path::Path::new("/fixture/original.md")
            );
            assert!(r.typing());
            assert_eq!(r.draw(), before);
            assert_eq!(r.selected_text().as_deref(), Some("parag"));
        }
    }
}
