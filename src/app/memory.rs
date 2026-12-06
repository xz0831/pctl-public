//! A read-only native Reader, with host-owned memory navigation.
use super::{Act, App, Id, Modal};
use crate::memory;
use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEventKind};
use serde_json::Value;
use std::time::Instant;

pub(super) struct MemoryCell {
    pub path: String,
    pub back: Vec<String>,
    pub snapshot: Option<memory::View>,
    /// The computer of the Memory view; a project's notes are read where the project is.
    pub home: String,
}
impl App {
    pub(super) fn open_memory(&mut self, machine: &str) {
        let project = Id::new(machine, memory::PROJECT);
        if let Some(cell) = self.tabs.get(&project).and_then(|t| {
            t.cells().into_iter().find(|c| {
                self.panes
                    .get(c)
                    .and_then(|p| p.doc.as_ref())
                    .is_some_and(|d| d.memory.is_some())
            })
        }) {
            self.goto_cell(cell);
            return;
        }
        // The cell in use stays in front of the person: its agent is shown beside the notes, in this
        // device-local view, and the real cell and its tabs are not touched.
        let from = self.project.clone().filter(|p| p.name != memory::PROJECT);
        let in_use = from
            .as_ref()
            .and_then(|_| self.panes.get(&self.focused())?.agent.clone());
        self.set_project(Some(project.clone()));
        self.memory_from = from;
        let mut cell = self.cell_for_person(&project);
        if let Some(agent) = in_use {
            self.panes.entry(cell).or_default().agent = Some(agent);
            cell = self.cell_for_person(&project);
        }
        let mut doc = super::DocCell::new(
            Id::new(machine, memory::PROJECT),
            "Memory".into(),
            &self.pal,
        );
        doc.memory = Some(MemoryCell {
            path: "MEMORY.md".into(),
            back: vec![],
            snapshot: None,
            home: machine.into(),
        });
        self.panes.entry(cell).or_default().doc = Some(doc);
        self.goto_cell(cell);
        self.in_sidebar = false;
        self.say("Memory is read-only · l Links · t Files · n Notes · Backspace Back · q Close");
    }
    /// Whether this cell is the memory notes.
    pub(super) fn is_memory_cell(&self, cell: u32) -> bool {
        self.panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .is_some_and(|d| d.memory.is_some())
    }
    /// Close the notes: their view goes (with the copy of the agent that stood beside them) and the
    /// project the person came from is back as it was.
    pub(super) fn close_memory(&mut self) {
        let Some(view) = self.project.clone().filter(|p| p.name == memory::PROJECT) else {
            return;
        };
        if let Some(tabs) = self.tabs.remove(&view) {
            for cell in tabs.cells() {
                self.drop_cell(cell);
            }
        }
        let back = self
            .memory_from
            .take()
            .filter(|p| self.tabs.contains_key(p));
        self.project = None;
        self.set_project(back);
    }
    pub(super) fn memory_go(&mut self, cell: u32, path: String) {
        if let Some(doc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut())
            && let Some(memory) = doc.memory.as_mut()
            && memory.path != path
        {
            if memory.back.len() == 64 {
                memory.back.remove(0);
            }
            memory.back.push(std::mem::replace(&mut memory.path, path));
            doc.reader = None;
            doc.note = "Opening memory…".into();
            doc.next_fetch = Instant::now();
        }
        self.memory_place(cell);
    }
    /// The notes of the project the person came from (read-only), where that project is.
    pub(super) fn memory_notes(&mut self, cell: u32) {
        match self.memory_from.clone() {
            Some(from) => self.memory_go(cell, format!("notes:{}", from.name)),
            None => self.say("Notes belong to a project; open Memory from one"),
        }
    }
    /// The cell reads a project's notes at the project's computer, the rest at its own.
    fn memory_place(&mut self, cell: u32) {
        let notes_at = self.memory_from.as_ref().map(|p| p.machine.clone());
        if let Some(doc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut())
            && let Some(m) = doc.memory.as_ref()
        {
            doc.doc.machine = match (m.path.starts_with("notes:"), notes_at) {
                (true, Some(at)) => at,
                _ => m.home.clone(),
            };
        }
    }
    pub(super) fn memory_back(&mut self, cell: u32) {
        if let Some(doc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut())
            && let Some(memory) = doc.memory.as_mut()
            && let Some(path) = memory.back.pop()
        {
            memory.path = path;
            doc.reader = None;
            doc.note = "Opening memory…".into();
            doc.next_fetch = Instant::now();
        }
        self.memory_place(cell);
    }
    pub(super) fn memory_picker(&mut self, cell: u32, files: bool) {
        let snapshot = self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .and_then(|d| d.memory.as_ref())
            .and_then(|m| m.snapshot.as_ref());
        let Some(snapshot) = snapshot else {
            return;
        };
        let items: Vec<_> = if files {
            snapshot
                .files
                .iter()
                .map(|f| (f.path.clone(), Act::MemoryOpen(cell, f.path.clone())))
                .collect()
        } else {
            snapshot
                .links
                .iter()
                .map(|l| (l.name.clone(), Act::MemoryOpen(cell, l.path.clone())))
                .collect()
        };
        if items.is_empty() {
            self.say("No resolved memory links in this file");
            return;
        }
        self.modal = Some(Modal::Menu {
            title: if files {
                "Memory files"
            } else {
                "Memory links"
            }
            .into(),
            items,
            x: self.term.x,
            y: self.term.y + 1,
            sel: 0,
        });
    }
    pub(super) fn memory_key(&mut self, cell: u32, key: KeyEvent) -> bool {
        let memory = self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .is_some_and(|d| d.memory.is_some());
        if !memory || self.reader_in(cell).is_some_and(|r| r.cursor().is_some()) {
            return false;
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => self.close_memory(),
            KeyCode::Char('l') | KeyCode::Enter => self.memory_picker(cell, false),
            KeyCode::Char('t') => self.memory_picker(cell, true),
            KeyCode::Char('n') => self.memory_notes(cell),
            KeyCode::Backspace => self.memory_back(cell),
            KeyCode::Char('r' | 'R') => {
                if let Some(d) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()) {
                    d.next_fetch = Instant::now();
                }
            }
            _ => return false,
        }
        true
    }
    pub(super) fn apply_memory(&mut self, cell: u32, answer: anyhow::Result<Value>) -> bool {
        let (w, h) = self
            .panes
            .get(&cell)
            .map_or((1, 1), |p| (p.inner.width.max(1), p.inner.height.max(1)));
        let machine = self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .map(|d| d.doc.machine.clone())
            .unwrap_or_default();
        let label = if machine.is_empty() {
            String::new()
        } else {
            self.label(&machine)
        };
        let Some(doc) = self.panes.get_mut(&cell).and_then(|p| p.doc.as_mut()) else {
            return false;
        };
        let Some(memory) = doc.memory.as_mut() else {
            return false;
        };
        let snapshot = answer.and_then(|v| Ok(serde_json::from_value::<memory::View>(v)?));
        match snapshot {
            Ok(snapshot) if snapshot.path == memory.path => {
                if memory.snapshot.as_ref() == Some(&snapshot) && doc.reader.is_some() {
                    return false;
                }
                let title = [
                    Some("Memory".to_string()),
                    (!label.is_empty()).then(|| label.clone()),
                    (snapshot.path != "MEMORY.md").then(|| snapshot.title.clone()),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
                let reader = doc.reader.get_or_insert_with(|| {
                    mdv::view::Reader::new(
                        mdv::view::DocInfo {
                            name: title.clone(),
                            path: snapshot.path.clone(),
                            project: None,
                            host: label,
                            converted: true,
                        },
                        super::doccell::style_for(&self.pal),
                        w,
                        h,
                    )
                });
                reader.set_text(&snapshot.overview_text(), None);
                doc.title = title;
                doc.size = (w, h);
                memory.snapshot = Some(snapshot);
            }
            Ok(_) => {
                doc.next_fetch = Instant::now();
                return false;
            }
            Err(e) => doc.note = format!("Memory unavailable: {e:#}"),
        }
        true
    }
    pub(super) fn memory_mouse(
        &mut self,
        cell: u32,
        row: u16,
        column: u16,
        kind: MouseEventKind,
    ) -> bool {
        let Some(pane) = self.panes.get(&cell) else {
            return false;
        };
        if pane
            .doc
            .as_ref()
            .and_then(|d| d.reader.as_ref())
            .is_some_and(|r| r.cursor().is_some())
        {
            return false;
        }
        if !pane.doc.as_ref().is_some_and(|d| d.memory.is_some())
            || row != pane.inner.height.saturating_sub(1)
        {
            return false;
        }
        if kind == MouseEventKind::Down(MouseButton::Left) {
            match column / 8 {
                0 => self.memory_picker(cell, false),
                1 => self.memory_picker(cell, true),
                2 => self.memory_notes(cell),
                3 => self.memory_back(cell),
                _ => {}
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_memory_cell_survives_project_refresh_without_becoming_a_shared_project() {
        assert!(
            crate::validate_name(memory::PROJECT).is_err(),
            "virtual view ID must not collide with a project name"
        );
        let mut app = App::new(
            crate::theme::ThemeName::ALL[0],
            super::super::keys::Keymap::defaults(),
        );
        app.term = ratatui::layout::Rect::new(27, 1, 80, 25);
        app.machines[0].loaded = true;
        app.open_memory("");
        let cell = app.focused();
        let update = super::super::Update::from_list(
            "",
            Ok(serde_json::json!({"projects":[],"sessions":[],"connected":true})),
        );
        app.apply(update);
        assert!(
            app.is_doc_cell(cell),
            "a normal project list removed the memory reader"
        );
        assert_eq!(
            app.project.as_ref().map(|p| p.name.as_str()),
            Some(memory::PROJECT)
        );
        assert!(app.tabs_json().is_empty(), "memory is a device-local view");
        assert!(
            app.view_json()["project"].is_null(),
            "do not persist a virtual registry project"
        );
    }

    #[test]
    fn a_projects_notes_are_read_where_the_project_is_and_back_means_the_memory_view() {
        let mut app = App::new(
            crate::theme::ThemeName::ALL[0],
            super::super::keys::Keymap::defaults(),
        );
        app.term = ratatui::layout::Rect::new(27, 1, 80, 25);
        app.machines[0].loaded = true;
        app.open_memory("");
        let cell = app.focused();
        let at = |app: &App| {
            let d = app.panes[&cell].doc.as_ref().unwrap();
            (
                d.doc.machine.clone(),
                d.memory.as_ref().unwrap().path.clone(),
            )
        };
        app.memory_from = None;
        app.memory_notes(cell);
        assert_eq!(
            at(&app),
            (String::new(), "MEMORY.md".into()),
            "no project, no notes"
        );
        app.memory_from = Some(Id::new("lab", "alpha"));
        app.memory_notes(cell);
        assert_eq!(at(&app), ("lab".into(), "notes:alpha".into()));
        app.memory_back(cell);
        assert_eq!(at(&app), (String::new(), "MEMORY.md".into()));
    }
}
