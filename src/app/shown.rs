//! The reader's `Shown` list: what agents showed in the project of the document a reader cell holds,
//! newest first, with a folded `done (N)` group at the end. The reader (mdv) draws the list and says
//! what the person did to a row; this module gives it the rows and acts on them. A document opens in
//! the same cell; a page, a picture or a PDF opens the way it always has (`open_item`).
use super::{
    App, DocCell, DocRow, Id,
    docs::{cells, fit_cells},
    gallery::glyph,
};
use crate::Core;
use mdv::view::{Reader, ShownAct};

/// A row of the Shown list.
#[allow(clippy::large_enum_variant)]
pub(super) enum ShownEntry {
    Item(DocRow),
    /// The group of finished items: how many, and whether it is open.
    Done(usize, bool),
}

impl App {
    /// The project a reader cell lists: its own when it was made for the list, else that of its
    /// document (while the document is listed).
    pub(super) fn shown_project(&self, cell: u32) -> Option<Id> {
        let dc = self.panes.get(&cell)?.doc.as_ref()?;
        if dc.memory.is_some() {
            return None;
        }
        if let Some(p) = &dc.list_only {
            return Some(p.clone());
        }
        let row = self
            .docs
            .iter()
            .chain(&self.done_docs)
            .find(|r| r.machine == dc.doc.machine && r.id == dc.doc.name)?;
        Some(Id::new(&row.machine, &row.project))
    }
    /// The rows of the list, in the order they are drawn.
    pub(super) fn shown_entries(&self, cell: u32) -> Vec<ShownEntry> {
        let Some(project) = self.shown_project(cell) else {
            return vec![];
        };
        let open = self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .is_some_and(|d| d.done_open);
        let mut live: Vec<DocRow> = vec![];
        let mut done: Vec<DocRow> = vec![];
        for d in self.docs.iter().chain(&self.done_docs) {
            if d.machine == project.machine && d.project == project.name {
                if d.done {
                    done.push(d.clone());
                } else {
                    live.push(d.clone());
                }
            }
        }
        live.sort_by_key(|d| std::cmp::Reverse(d.shown));
        done.sort_by_key(|d| std::cmp::Reverse(d.shown));
        let mut rows: Vec<ShownEntry> = live.into_iter().map(ShownEntry::Item).collect();
        if !done.is_empty() {
            rows.push(ShownEntry::Done(done.len(), open));
            if open {
                rows.extend(done.into_iter().map(ShownEntry::Item));
            }
        }
        rows
    }
    /// The list as text for a side list `width` columns wide, and the row of the document the cell
    /// holds.
    fn shown_lines(&self, cell: u32, width: usize) -> (Vec<String>, Vec<String>, Option<usize>) {
        let body = width.saturating_sub(2);
        let me = self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .filter(|d| !d.browsing())
            .map(|d| d.doc.clone());
        let mut current = None;
        let entries = self.shown_entries(cell);
        let keys = entries
            .iter()
            .map(|e| match e {
                ShownEntry::Done(..) => "done".to_string(),
                ShownEntry::Item(d) => format!("{}/{}", d.machine, d.id),
            })
            .collect();
        let rows = entries
            .iter()
            .enumerate()
            .map(|(n, e)| match e {
                ShownEntry::Done(count, open) => {
                    format!("{} done ({count})", if *open { "▾" } else { "▸" })
                }
                ShownEntry::Item(d) => {
                    if me
                        .as_ref()
                        .is_some_and(|m| m.machine == d.machine && m.name == d.id)
                    {
                        current = Some(n);
                    }
                    let mut marks = vec![];
                    if d.new && !d.done {
                        marks.push("new");
                    }
                    if d.versions > 1 {
                        marks.push("v2");
                    }
                    let tail = marks.join(" ");
                    let room = body
                        .saturating_sub(2 + if tail.is_empty() { 0 } else { cells(&tail) + 1 })
                        .max(4);
                    let title = fit_cells(&d.title, room);
                    let pad = body.saturating_sub(2 + cells(&title) + cells(&tail)).max(1);
                    format!(
                        "{} {title}{}{tail}",
                        glyph(&d.kind),
                        if tail.is_empty() {
                            String::new()
                        } else {
                            " ".repeat(pad)
                        }
                    )
                }
            })
            .collect();
        (rows, keys, current)
    }
    /// Give a cell's reader the current rows of its Shown list (it is offered only where the cell's
    /// document has a project).
    pub(super) fn refresh_shown(&mut self, cell: u32) {
        let Some(cols) = self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .and_then(|d| d.reader.as_ref())
            .map(|r| r.side_columns())
        else {
            return;
        };
        if self.shown_project(cell).is_none() {
            return;
        }
        let (rows, keys, current) = self.shown_lines(cell, cols);
        if let Some(dc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()) {
            let synced = std::mem::replace(&mut dc.synced, true);
            if let Some(r) = dc.reader.as_mut() {
                r.set_shown(rows, keys, current);
                if !synced {
                    r.shown_to_current();
                }
            }
        }
    }
    /// A reader for a cell made for the list alone: a line of text, the list shown, and the folders
    /// of the project when it is on this computer.
    pub(super) fn ensure_listing_reader(&mut self, cell: u32, w: u16, h: u16) {
        let pal = self.pal;
        let Some(project) = self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .filter(|d| d.reader.is_none())
            .and_then(|d| d.list_only.clone())
        else {
            return;
        };
        let label = self.label(&project.machine);
        let dir = self
            .machines
            .iter()
            .find(|m| m.id == project.machine)
            .and_then(|m| m.projects.iter().find(|(n, _)| *n == project.name))
            .map(|(_, path)| std::path::PathBuf::from(path));
        let mut r = Reader::new(
            mdv::view::DocInfo {
                path: String::new(),
                name: "Documents".into(),
                project: Some(project.name.clone()),
                host: if project.machine.is_empty() {
                    String::new()
                } else {
                    label.clone()
                },
                converted: false,
            },
            super::doccell::style_for(&pal),
            w,
            h,
        );
        r.set_text(
            "# Documents\n\nWhat agents showed in this project is in the list. Enter opens one here.\n",
            None,
        );
        let listed = project.machine.is_empty()
            || self
                .machines
                .iter()
                .find(|m| m.id == project.machine)
                .is_some_and(|m| m.can("folders"));
        match dir.filter(|_| listed) {
            Some(dir) if project.machine.is_empty() => r.set_folder(dir),
            Some(dir) => r.remote_folder(dir),
            None => r.folders_note(Some(format!("folders of {label} are not listed yet"))),
        }
        if let Some(dc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()) {
            super::doccell::set_list(&mut r, dc.list.unwrap_or(Some(mdv::view::List::Shown)));
            dc.reader = Some(r);
            dc.size = (w, h);
        }
    }
    /// The project's list in a cell: the one that shows it already, else a new one.
    pub(super) fn open_documents(&mut self, project: &Id) {
        let shown = self.tabs.get(project).and_then(|tabs| {
            tabs.cells().into_iter().find(|c| {
                self.panes
                    .get(c)
                    .and_then(|p| p.doc.as_ref())
                    .is_some_and(|d| d.list_only.as_ref() == Some(project))
            })
        });
        if let Some(cell) = shown {
            if let Some(dc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()) {
                dc.list = Some(Some(mdv::view::List::Shown));
                if let Some(r) = dc.reader.as_mut() {
                    r.show_shown(true);
                }
            }
            return self.goto_cell(cell);
        }
        self.collapsed.remove(project);
        self.set_project(Some(project.clone()));
        let cell = self.cell_for_person(project);
        if !self.put_listing(cell, project) {
            return;
        }
        self.goto_cell(cell);
    }
    fn put_listing(&mut self, cell: u32, project: &Id) -> bool {
        if !self.doc_can_replace(cell) {
            return false;
        }
        let pal = self.pal;
        self.stash_doc_pane(cell);
        let pane = self.panes.entry(cell).or_default();
        let old = pane.agent.take();
        pane.view.next = None;
        pane.card = None;
        pane.want_doc = None;
        pane.doc = Some(DocCell::listing(project.clone(), &pal));
        self.release(old);
        self.stamp(cell);
        self.sel = None;
        true
    }
    /// What the person did to a row of the Shown list.
    pub(super) fn shown_effect(&mut self, core: &Core, cell: u32, act: ShownAct, i: usize) {
        let entries = self.shown_entries(cell);
        match (entries.get(i), act) {
            (Some(ShownEntry::Done(..)), ShownAct::Open) => {
                if let Some(dc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()) {
                    dc.done_open = !dc.done_open;
                }
            }
            (Some(ShownEntry::Item(d)), ShownAct::Open) => self.open_shown(core, cell, d),
            (Some(ShownEntry::Item(d)), ShownAct::Done) if !d.done => {
                self.run_act(core, super::Act::DocDone(Id::new(&d.machine, &d.id)));
            }
            (Some(ShownEntry::Item(_)), ShownAct::Done) => self.say("It is done already"),
            (Some(ShownEntry::Item(d)), ShownAct::Copy) => {
                let n = d.path.chars().count();
                let way = crate::view::copy(&d.path, false);
                self.say(match way {
                    mdv::view::CopyOutcome::Failed(why) => format!("Copy failed: {why}"),
                    _ => format!("Copied the path ({n} characters)"),
                });
            }
            _ => {}
        }
    }
    /// A document opens in this cell (a wide cell keeps the list); one already
    /// shown in another cell is gone to; the other kinds open the way the gallery opens them.
    fn open_shown(&mut self, core: &Core, cell: u32, d: &DocRow) {
        let id = Id::new(&d.machine, &d.id);
        if d.kind != "document" || !d.native || d.card() {
            return self.open_item(core, d);
        }
        match self.doc_cell_of(&id) {
            // Already here: a list that covers the document goes away.
            Some(c) if c == cell => {
                self.return_to_document(cell);
                if let Some(r) = self.navigator_in(cell).filter(|r| r.overlaid()) {
                    r.show_shown(false);
                }
                return;
            }
            Some(c) => {
                self.return_to_document(c);
                return self.goto_cell(c);
            }
            None => {}
        }
        let open = self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .is_some_and(|dc| dc.done_open);
        let list = self
            .navigator_in(cell)
            .and_then(|r| if r.overlaid() { None } else { r.side_list() });
        if !self.put_doc(cell, d) {
            return;
        }
        self.mark_read(&id);
        // The list is the project's own (that is where the row was picked): a wide cell keeps it, a
        // narrow one shows the document.
        if let Some(dc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()) {
            dc.done_open = open;
            dc.list = Some(list);
        }
    }
}
