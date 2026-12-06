//! Pane and tab-group gestures. Targets are previews until a release or Enter commits the move.
use super::layout::Side;
use super::tabs::{Carry, Drop};
use super::{App, Hit, Id};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    widgets::{Block, Borders, Paragraph},
};

const HOVER: std::time::Duration = std::time::Duration::from_millis(400);

#[derive(Clone)]
enum Target {
    Reorder(String),
    Place(Drop),
}
enum Input {
    Keyboard,
    Pressed(u16, u16),
    Dragging {
        hover: Option<(String, std::time::Instant)>,
    },
}
pub(super) struct Dock {
    project: Id,
    carry: Carry,
    origin: u32,
    origin_tab: String,
    target: Option<Target>,
    input: Input,
}
impl Dock {
    pub(super) fn keyboard(&self) -> bool {
        matches!(self.input, Input::Keyboard)
    }
    fn carries(&self, cell: u32, app: &App) -> bool {
        match &self.carry {
            Carry::Pane(c) => *c == cell,
            Carry::Tab(id) => app
                .tabs
                .get(&self.project)
                .and_then(|t| t.locate(cell).map(|(at, _)| &t.list[at].id == id))
                .unwrap_or(false),
        }
    }
}

impl App {
    fn begin_dock(&mut self, carry: Carry, input: Input) {
        let Some(project) = self.project.clone() else {
            return;
        };
        let Some(origin_tab) = self.tabs().map(|t| t.tab().id.clone()) else {
            return;
        };
        self.stop_pane_gesture();
        self.sel = None;
        self.press = None;
        self.dragging = None;
        self.dock = Some(Dock {
            project,
            carry,
            origin: self.focused(),
            origin_tab,
            target: None,
            input,
        });
    }
    pub(super) fn pick_dock(&mut self, carry: Carry, m: MouseEvent) {
        self.begin_dock(carry, Input::Pressed(m.column, m.row));
    }
    pub(super) fn start_dock(&mut self, carry: Carry) {
        self.begin_dock(carry, Input::Keyboard);
        let mut cell = self.dock_cells().into_iter().next();
        if cell.is_none() {
            let other = self.tabs().and_then(|tabs| {
                tabs.list.iter().enumerate().find_map(|(at, tab)| {
                    tab.tree
                        .leaves()
                        .into_iter()
                        .copied()
                        .find(|c| self.dock.as_ref().is_some_and(|d| !d.carries(*c, self)))
                        .map(|c| (at, c))
                })
            });
            if let Some((tab, c)) = other {
                self.preview_tab(tab);
                cell = Some(c);
            }
        }
        let target = cell.map(|c| Target::Place(Drop::Pane(c, None)));
        if let Some(dock) = &mut self.dock {
            dock.target = target;
        }
    }
    fn restore_dock(&mut self, dock: &Dock) {
        self.set_project(Some(dock.project.clone()));
        if let Some(tabs) = self.tabs.get_mut(&dock.project)
            && let Some(at) = tabs.list.iter().position(|t| t.id == dock.origin_tab)
        {
            tabs.active = at;
            if let Some((_, focus)) = tabs.locate(dock.origin).filter(|(t, _)| *t == at) {
                tabs.list[at].tree.focus = focus;
            }
        }
        self.ask_sizes();
        self.laid_out();
    }
    pub(super) fn cancel_dock(&mut self) {
        if let Some(dock) = self.dock.take() {
            self.restore_dock(&dock);
        }
    }
    fn preview_tab(&mut self, tab: usize) {
        if let Some(tabs) = self.project.as_ref().and_then(|p| self.tabs.get_mut(p)) {
            if tab >= tabs.list.len() || tabs.active == tab {
                return;
            }
            tabs.active = tab;
        }
        self.ask_sizes();
        self.laid_out();
    }
    fn finish_dock(&mut self) {
        let Some(dock) = self.dock.take() else { return };
        let area = self.term;
        let result = match (&dock.target, self.tabs.get_mut(&dock.project)) {
            (Some(Target::Reorder(to)), Some(tabs)) => {
                let from = match &dock.carry {
                    Carry::Tab(id) => tabs.list.iter().position(|t| &t.id == id),
                    _ => None,
                };
                let to = tabs.list.iter().position(|t| &t.id == to);
                if let (Some(from), Some(to)) = (from, to) {
                    tabs.move_tab(from, to);
                    Ok(from != to)
                } else {
                    Ok(false)
                }
            }
            (Some(Target::Place(target)), Some(tabs)) => tabs.dock(&dock.carry, target, area),
            _ => Ok(false),
        };
        match result {
            Ok(true) => {
                if matches!(dock.target, Some(Target::Reorder(_))) {
                    self.restore_dock(&dock);
                    self.manual_tab(self.tabs().map_or(0, |t| t.active));
                } else {
                    let tabs = &self.tabs[&dock.project];
                    let cells = tabs
                        .tab()
                        .tree
                        .leaves()
                        .into_iter()
                        .copied()
                        .collect::<Vec<_>>();
                    let picked = *tabs.tab().tree.focused();
                    for cell in cells {
                        self.stamp(cell);
                    }
                    self.goto_cell(picked);
                    self.ask_sizes();
                    self.laid_out();
                }
                self.save_soon();
            }
            result => {
                self.restore_dock(&dock);
                if let Err(why) = result {
                    self.say(why);
                }
            }
        }
    }
    fn tab_under_drag(&self, column: u16, row: u16) -> Option<(String, bool)> {
        if row != self.term.y.saturating_sub(1)
            || column < self.term.x.saturating_sub(1)
            || column >= self.term.right()
        {
            return None;
        }
        let tabs = self.tabs()?;
        let shown = self
            .hits
            .iter()
            .filter_map(|(r, h)| match h {
                Hit::Tab(t) => Some((*t, *r)),
                _ => None,
            })
            .collect::<Vec<_>>();
        let (at, rect) = shown
            .iter()
            .find(|(_, r)| column < r.right())
            .or_else(|| shown.last())?;
        Some((
            tabs.list.get(*at)?.id.clone(),
            rect.contains((column, row).into()),
        ))
    }
    fn dock_target(&self, column: u16, row: u16) -> Option<Target> {
        let dock = self.dock.as_ref()?;
        if self.project.as_ref() != Some(&dock.project) {
            return None;
        }
        if let Some((id, _)) = self.tab_under_drag(column, row) {
            return Some(match dock.carry {
                Carry::Tab(_) => Target::Reorder(id),
                Carry::Pane(_) => Target::Place(Drop::Tab(id)),
            });
        }
        let (at, rect) = self
            .tree()
            .geometry(self.term)
            .cells
            .into_iter()
            .find(|(_, r)| r.contains((column, row).into()))?;
        let cell = **self.tree().leaves().get(at)?;
        let x = u64::from(column.saturating_sub(rect.x));
        let y = u64::from(row.saturating_sub(rect.y));
        let w = u64::from(rect.width).max(1);
        let h = u64::from(rect.height).max(1);
        let edges = [
            (x * h, Side::Left),
            ((w - 1 - x) * h, Side::Right),
            (y * w, Side::Up),
            ((h - 1 - y) * w, Side::Down),
        ];
        let (distance, side) = edges.into_iter().min_by_key(|(d, _)| *d)?;
        Some(Target::Place(Drop::Pane(
            cell,
            (distance * 4 < w * h).then_some(side),
        )))
    }
    pub(super) fn dock_due(&self) -> std::time::Duration {
        match self.dock.as_ref().map(|d| &d.input) {
            Some(Input::Dragging {
                hover: Some((_, at)),
            }) => (*at + HOVER).saturating_duration_since(std::time::Instant::now()),
            _ => super::IDLE,
        }
    }
    pub(super) fn drive_dock(&mut self) -> bool {
        if self.modal.is_some() && self.dock.is_some() {
            self.cancel_dock();
            return true;
        }
        let to = self.dock.as_ref().and_then(|d| match &d.input {
            Input::Dragging {
                hover: Some((id, at)),
            } if at.elapsed() >= HOVER => Some(id.clone()),
            _ => None,
        });
        let Some(id) = to else { return false };
        if let Some(Dock {
            input: Input::Dragging { hover },
            ..
        }) = &mut self.dock
        {
            *hover = None;
        }
        if let Some(at) = self
            .tabs()
            .and_then(|t| t.list.iter().position(|t| t.id == id))
        {
            self.preview_tab(at);
        }
        true
    }
    pub(super) fn dock_mouse(&mut self, m: MouseEvent) -> bool {
        if self.modal.is_some() {
            self.cancel_dock();
            return false;
        }
        if self.dock.is_none() {
            if m.kind == MouseEventKind::Down(MouseButton::Left)
                && m.modifiers.contains(KeyModifiers::ALT)
                && let Some(at) = self.tree().geometry(self.term).cell_at(m.column, m.row)
                && let Some(cell) = self.tree().leaves().get(at).copied().copied()
            {
                self.focus_pane(cell);
                self.pick_dock(Carry::Pane(cell), m);
                return true;
            }
            return false;
        }
        match m.kind {
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.dock.as_ref().is_some_and(|d| matches!(d.input, Input::Pressed(x,y) if x.abs_diff(m.column).max(y.abs_diff(m.row)) < 2)) { return true }
                let target = self.dock_target(m.column, m.row);
                let hover = self
                    .tab_under_drag(m.column, m.row)
                    .filter(|(id, over)| *over && self.tabs().is_some_and(|t| &t.tab().id != id))
                    .map(|(id, _)| id);
                if let Some(dock) = &mut self.dock {
                    let old = match &dock.input {
                        Input::Dragging { hover } => hover.clone(),
                        _ => None,
                    };
                    let hover = hover.map(|id| {
                        let at = old
                            .filter(|(was, _)| *was == id)
                            .map_or_else(std::time::Instant::now, |(_, at)| at);
                        (id, at)
                    });
                    dock.input = Input::Dragging { hover };
                    dock.target = target;
                }
                self.drive_dock();
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if self
                    .dock
                    .as_ref()
                    .is_some_and(|d| matches!(d.input, Input::Dragging { .. }))
                {
                    let target = self.dock_target(m.column, m.row);
                    if let Some(dock) = &mut self.dock {
                        dock.target = target;
                    }
                    self.finish_dock();
                } else {
                    self.cancel_dock();
                }
            }
            MouseEventKind::Down(_) => {
                self.cancel_dock();
                return false;
            }
            MouseEventKind::Up(_) => self.cancel_dock(),
            _ => {}
        }
        true
    }
    fn dock_cells(&self) -> Vec<u32> {
        self.tree()
            .leaves()
            .into_iter()
            .copied()
            .filter(|c| self.dock.as_ref().is_some_and(|d| !d.carries(*c, self)))
            .collect()
    }
    /// Return false for a lost mouse release, so the same key continues through normal dispatch.
    pub(super) fn dock_key(&mut self, k: KeyEvent) -> bool {
        if self.modal.is_some() {
            self.cancel_dock();
            return false;
        }
        if k.code == KeyCode::Esc {
            self.cancel_dock();
            return true;
        }
        if self.modal.is_some() || self.dock.as_ref().is_none_or(|d| !d.keyboard()) {
            self.cancel_dock();
            return false;
        }
        if k.code == KeyCode::Enter {
            self.finish_dock();
            return true;
        }
        let tab = match k.code {
            KeyCode::Char('n') => self.tabs().map(|t| (t.active + 1) % t.list.len()),
            KeyCode::Char('p') => self
                .tabs()
                .map(|t| (t.active + t.list.len() - 1) % t.list.len()),
            KeyCode::Char(d @ '1'..='9') => Some(d as usize - '1' as usize),
            _ => None,
        };
        if let Some(t) = tab {
            self.preview_tab(t);
            let target = self
                .tabs()
                .map(|t| Target::Place(Drop::Tab(t.tab().id.clone())));
            if let Some(dock) = &mut self.dock {
                dock.target = target;
            }
            return true;
        }
        let cells = self.dock_cells();
        let cell = self
            .dock
            .as_ref()
            .and_then(|d| match d.target {
                Some(Target::Place(Drop::Pane(c, _))) => Some(c),
                _ => None,
            })
            .filter(|c| cells.contains(c))
            .or_else(|| cells.first().copied());
        let target = match k.code {
            KeyCode::Tab | KeyCode::BackTab if !cells.is_empty() => {
                let at = cell
                    .and_then(|c| cells.iter().position(|v| *v == c))
                    .unwrap_or(0);
                let step = if k.code == KeyCode::BackTab {
                    cells.len() - 1
                } else {
                    1
                };
                Some(Target::Place(Drop::Pane(
                    cells[(at + step) % cells.len()],
                    None,
                )))
            }
            KeyCode::Left => cell.map(|c| Target::Place(Drop::Pane(c, Some(Side::Left)))),
            KeyCode::Right => cell.map(|c| Target::Place(Drop::Pane(c, Some(Side::Right)))),
            KeyCode::Up => cell.map(|c| Target::Place(Drop::Pane(c, Some(Side::Up)))),
            KeyCode::Down => cell.map(|c| Target::Place(Drop::Pane(c, Some(Side::Down)))),
            KeyCode::Char(' ') => cell.map(|c| Target::Place(Drop::Pane(c, None))),
            KeyCode::Char('t') => self
                .tabs()
                .map(|t| Target::Place(Drop::Tab(t.tab().id.clone()))),
            _ => return true,
        };
        if let Some(dock) = &mut self.dock {
            dock.target = target;
        }
        true
    }

    pub(super) fn render_dock(&self, f: &mut Frame) {
        let Some(dock) = &self.dock else { return };
        if matches!(dock.input, Input::Pressed(..)) {
            return;
        }
        let rect = match &dock.target {
            Some(Target::Reorder(id) | Target::Place(Drop::Tab(id))) => self.hits.iter().find_map(|(r, h)| {
                matches!(h, Hit::Tab(t) if self.tabs().is_some_and(|tabs| tabs.list.get(*t).is_some_and(|tab| &tab.id == id))).then_some(*r)
            }),
            Some(Target::Place(Drop::Pane(cell, side))) => self.panes.get(cell).map(|p| {
                let r = p.outer;
                match side {
                    Some(Side::Left) => Rect { width: (r.width / 2).max(1), ..r },
                    Some(Side::Right) => Rect { x: r.x + r.width / 2, width: r.width - r.width / 2, ..r },
                    Some(Side::Up) => Rect { height: (r.height / 2).max(1), ..r },
                    Some(Side::Down) => Rect { y: r.y + r.height / 2, height: r.height - r.height / 2, ..r },
                    None => r,
                }
            }),
            None => None,
        };
        if let Some(rect) = rect {
            if rect.height == 1 {
                f.buffer_mut().set_style(
                    rect,
                    Style::default()
                        .fg(self.pal.accent)
                        .add_modifier(Modifier::UNDERLINED),
                );
            } else {
                f.render_widget(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(self.pal.accent)),
                    rect,
                );
            }
        }
        let area = f.area();
        let text = if dock.keyboard() {
            "Dock: n/p tabs · Tab panes · arrows edge · Space centre · Enter · Esc"
        } else {
            "Dock: bar reorders tabs · hold label for panes · edge docks · centre joins/swaps · Esc"
        };
        f.render_widget(
            Paragraph::new(text).style(self.pal.base()),
            Rect {
                y: area.bottom() - 1,
                height: 1,
                ..area
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Modal, tests::app_with};
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn draw(app: &mut App) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(120, 34)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        terminal
    }
    fn mouse(kind: MouseEventKind, x: u16, y: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        }
    }
    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn a_lost_release_cancels_the_mouse_move_and_processes_the_next_key() {
        let mut app = app_with(&["a", "b"]);
        let project = Id::new("", "p");
        app.settle_tabs(&project);
        let root = tempfile::tempdir().unwrap();
        let core = crate::Core::new(root.path().join("s"), "/unused".into()).unwrap();
        app.pick_dock(
            Carry::Pane(app.focused()),
            mouse(MouseEventKind::Down(MouseButton::Left), 30, 1),
        );
        app.key(
            &core,
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
        );
        app.key(&core, key(KeyCode::Char('?')));
        assert!(matches!(app.modal, Some(Modal::Help)));
    }

    #[test]
    fn keyboard_docking_starts_with_another_pane_as_its_target() {
        let mut app = app_with(&["a", "b"]);
        let project = Id::new("", "p");
        app.settle_tabs(&project);
        let source = app.focused();
        let other = *app
            .tree()
            .leaves()
            .into_iter()
            .find(|c| **c != source)
            .unwrap();
        app.start_dock(Carry::Pane(source));
        app.dock_key(key(KeyCode::Right));
        app.dock_key(key(KeyCode::Enter));
        assert_eq!(app.tree().leaves(), [&other, &source]);
    }

    #[test]
    fn a_tab_hover_waits_and_a_modal_cancels_to_the_origin() {
        let mut app = app_with(&["a", "b", "c", "d", "e"]);
        app.settle_tabs(&Id::new("", "p"));
        draw(&mut app);
        let source = app.tabs().unwrap().tab().id.clone();
        let (rect, _) = app
            .hits
            .iter()
            .find(|(_, h)| matches!(h, Hit::Tab(1)))
            .unwrap();
        let (x, y) = (rect.x + 2, rect.y);
        app.pick_dock(
            Carry::Tab(source.clone()),
            mouse(MouseEventKind::Down(MouseButton::Left), 30, 0),
        );
        app.dock_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), x, y));
        assert_eq!(
            app.tabs().unwrap().tab().id,
            source,
            "hover must not switch immediately"
        );
        std::thread::sleep(std::time::Duration::from_millis(450));
        app.tick();
        assert_ne!(app.tabs().unwrap().tab().id, source);
        app.modal = Some(Modal::Help);
        app.tick();
        assert_eq!(app.tabs().unwrap().tab().id, source);
        assert!(app.dock.is_none());
    }
    #[test]
    fn one_cell_motion_is_still_a_click_and_has_no_hover_deadline() {
        let mut app = app_with(&["a", "b", "c", "d", "e"]);
        app.settle_tabs(&Id::new("", "p"));
        draw(&mut app);
        let before = app.tabs().unwrap().clone();
        let source = before.tab().id.clone();
        app.pick_dock(
            Carry::Tab(source),
            mouse(MouseEventKind::Down(MouseButton::Left), 30, 0),
        );
        app.dock_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 31, 0));
        let terminal = draw(&mut app);
        let line = (0..120)
            .map(|x| terminal.backend().buffer()[(x, 33)].symbol())
            .collect::<String>();
        assert!(!line.contains("Dock:"));
        assert_eq!(app.dock_due(), super::super::IDLE);
        app.dock_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 31, 0));
        assert_eq!(app.tabs().unwrap(), &before);
    }

    #[test]
    fn hover_does_not_read_a_document_and_cancel_disarms_its_deadline() {
        let mut app = app_with(&["a", "b", "c", "d", "e"]);
        app.settle_tabs(&Id::new("", "p"));
        draw(&mut app);
        let target = *app.tabs().unwrap().list[1].tree.focused();
        let doc = Id::new("", "preview");
        app.docs = super::super::docs::parse(
            "",
            &serde_json::json!({"docs":[{"id":"preview","project":"p","title":"Preview","kind":"image","new":true}]}),
        );
        app.panes.get_mut(&target).unwrap().card = Some(doc);
        let source = app.tabs().unwrap().tab().id.clone();
        let rect = app
            .hits
            .iter()
            .find(|(_, h)| matches!(h, Hit::Tab(1)))
            .unwrap()
            .0;
        app.pick_dock(
            Carry::Tab(source.clone()),
            mouse(MouseEventKind::Down(MouseButton::Left), 30, 0),
        );
        app.dock_mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            rect.x + 2,
            0,
        ));
        if let Some(Dock {
            input: Input::Dragging {
                hover: Some((_, at)),
            },
            ..
        }) = &mut app.dock
        {
            *at -= HOVER;
        }
        assert!(app.drive_dock());
        assert!(app.reads.is_empty());
        assert!(app.docs[0].new);
        app.modal = Some(Modal::Help);
        app.drive_dock();
        assert_eq!(app.tabs().unwrap().tab().id, source);
        assert_eq!(app.dock_due(), super::super::IDLE);
        assert!(app.reads.is_empty());
    }
}
