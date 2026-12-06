use super::*;

pub(super) type Cell = (usize, usize);
const EDGE_EVERY: Duration = Duration::from_millis(80);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Owner {
    machine: String,
    pane: String,
    run: String,
    generation: u64,
}

#[derive(Clone)]
pub(super) struct Painted {
    owner: Owner,
    rows: Arc<Vec<term::Row>>,
    area: Rect,
    size: (u16, u16),
    scroll: usize,
    alt: bool,
    covered: Option<std::ops::Range<u16>>,
    origin: u16,
}

pub(super) struct Reading {
    painted: Painted,
    pub rows: Arc<Vec<term::Row>>,
    pub top: usize,
    complete: bool,
    area: Rect,
    track: Option<u16>,
    pending: Option<(Instant, mpsc::Receiver<Result<Value>>)>,
}

enum Kind {
    Selection,
    Rail { grab: Option<usize> },
}

pub(super) struct Gesture {
    cell: u32,
    kind: Kind,
    x: u16,
    y: u16,
    next: Instant,
    moved: bool,
}

impl Gesture {
    pub fn selection(cell: u32, x: u16, y: u16) -> Self {
        Self {
            cell,
            kind: Kind::Selection,
            x,
            y,
            next: Instant::now() + EDGE_EVERY,
            moved: false,
        }
    }
}

fn characters(row: &term::Row, width: u16) -> String {
    term::row_cells(row)
        .into_iter()
        .filter(|(_, x, w)| x + w <= usize::from(width))
        .map(|(c, _, _)| c)
        .collect::<String>()
        .trim_end_matches(' ')
        .to_string()
}

impl Reading {
    fn resize(&mut self, area: Rect) -> bool {
        if self.area == area {
            return false;
        }
        self.area = area;
        self.pending = None;
        self.track = None;
        self.top = self.top.min(self.max_top(area.height));
        true
    }
    fn extend(&mut self, v: &Value) -> Option<usize> {
        let s = Screen::from_answer(v);
        if v["ok"] != true
            || v["complete"] != true
            || s.alt
            || s.size != self.painted.size
            || s.alt != self.painted.alt
            || v["pane"] != self.painted.owner.pane
            || v["run"] != self.painted.owner.run
        {
            return None;
        }
        let rows = term::parse_capture(&s.text);
        let top = rows
            .len()
            .checked_sub(self.painted.rows.len() + self.painted.scroll)?;
        let end = top.checked_add(self.painted.rows.len())?;
        if !rows
            .get(top..end)?
            .iter()
            .zip(self.painted.rows.iter())
            .all(|(a, b)| {
                characters(a, self.painted.area.width) == characters(b, self.painted.area.width)
            })
        {
            return None;
        }
        self.rows = Arc::new(rows);
        self.top += top;
        self.complete = true;
        Some(top)
    }

    fn max_top(&self, height: u16) -> usize {
        self.rows.len().saturating_sub(usize::from(height))
    }

    fn thumb(&self, height: u16) -> (usize, usize) {
        thumb(self.rows.len(), self.top, height)
    }

    fn track_top(&self, y: u16, grab: Option<usize>) -> usize {
        let (_, len) = self.thumb(self.area.height);
        let travel = usize::from(self.area.height).saturating_sub(len);
        let y = usize::from(y.saturating_sub(self.area.y)).saturating_sub(grab.unwrap_or(len / 2));
        y.min(travel).saturating_mul(self.max_top(self.area.height)) / travel.max(1)
    }
}

fn thumb(total: usize, top: usize, height: u16) -> (usize, usize) {
    let h = usize::from(height);
    if h == 0 {
        return (0, 0);
    }
    let len = (h.saturating_mul(h) / total.max(1)).clamp(1, h);
    let pos = top.saturating_mul(h - len) / total.saturating_sub(h).max(1);
    (pos, len)
}

impl App {
    pub(super) fn reading_valid(&self, id: u32) -> bool {
        self.panes
            .get(&id)
            .and_then(|p| p.reading.as_ref())
            .is_some_and(|r| self.reading_owner(id).as_ref() == Some(&r.painted.owner))
    }

    pub(super) fn invalidate_reading(&mut self, id: u32) {
        if let Some(p) = self.panes.get_mut(&id) {
            p.reading = None;
            p.painted = None;
        }
        if self.sel.is_some_and(|s| s.0 == id) {
            self.sel = None;
        }
        if self.press == Some(id) {
            self.press = None;
        }
        if self.pane_gesture.as_ref().is_some_and(|g| g.cell == id) {
            self.pane_gesture = None;
        }
    }

    pub(super) fn plain_pane_click(&self) -> bool {
        self.pane_gesture
            .as_ref()
            .is_some_and(|g| matches!(g.kind, Kind::Selection) && !g.moved)
    }

    pub(super) fn covered_pane_text(&self, id: u32, column: u16, row: u16) -> bool {
        self.panes
            .get(&id)
            .and_then(|p| p.painted.as_ref())
            .is_some_and(|p| {
                row == p.area.y
                    && p.covered
                        .as_ref()
                        .is_some_and(|r| r.contains(&column.saturating_sub(p.area.x)))
            })
    }
    fn reading_owner(&self, id: u32) -> Option<Owner> {
        let a = self.agent_in(id).filter(|a| a.running())?;
        Some(Owner {
            machine: a.machine.clone(),
            pane: a.pane.clone()?,
            run: a.run.clone()?,
            generation: self.mach(&a.machine).map_or(0, Mach::generation),
        })
    }

    pub(super) fn record_painted(&mut self, id: u32, area: Rect) {
        let Some(owner) = self.reading_owner(id) else {
            self.invalidate_reading(id);
            return;
        };
        if self
            .panes
            .get(&id)
            .and_then(|p| p.reading.as_ref())
            .is_some()
            && !self.reading_valid(id)
        {
            self.invalidate_reading(id);
        }
        let skip = usize::from(self.rows_skip(id));
        let pane = self.panes.get_mut(&id).unwrap();
        if pane.view.run.as_deref() != Some(&owner.run) {
            pane.painted = None;
            return;
        }
        let covered = if pane.view.size.0 > area.width || pane.view.size.1 > area.height {
            Some(0..area.width)
        } else if pane.reading.is_none() && pane.view.scroll > 0 {
            let n = format!(
                " ↑ {} lines back · scroll down or type to return ",
                pane.view.scroll
            )
            .chars()
            .count();
            Some(
                area.width
                    .saturating_sub(n.min(usize::from(area.width)) as u16)
                    ..area.width,
            )
        } else {
            None
        };
        if let Some(reading) = &mut pane.reading {
            if reading.resize(area) {
                self.pane_gesture = None;
                self.press = None;
            }
            pane.painted = Some(Painted {
                rows: Arc::new(
                    reading
                        .rows
                        .iter()
                        .skip(reading.top)
                        .take(usize::from(area.height))
                        .cloned()
                        .collect(),
                ),
                area,
                covered,
                scroll: reading.max_top(area.height).saturating_sub(reading.top),
                ..reading.painted.clone()
            });
            return;
        }
        pane.painted = Some(Painted {
            owner,
            rows: Arc::new(
                pane.view
                    .rows
                    .iter()
                    .skip(skip)
                    .take(usize::from(area.height))
                    .cloned()
                    .collect(),
            ),
            area,
            size: pane.view.size,
            scroll: pane.view.scroll,
            alt: pane.view.alt,
            covered,
            origin: skip as u16,
        });
    }

    pub(super) fn begin_reading(&mut self, core: &Core, id: u32) -> bool {
        if self
            .panes
            .get(&id)
            .is_some_and(|p| p.reading.as_ref().is_some_and(|r| r.complete))
        {
            if !self.reading_valid(id) {
                self.invalidate_reading(id);
                return false;
            }
            let p = self.panes.get_mut(&id).unwrap();
            p.reading.as_mut().unwrap().resize(p.inner);
            return true;
        }
        let Some(painted) = self.panes.get(&id).and_then(|p| p.painted.clone()) else {
            return false;
        };
        if self.reading_owner(id).as_ref() != Some(&painted.owner) {
            return false;
        }
        let pending = if painted.alt {
            self.say("Selecting this screen only");
            None
        } else if painted.owner.machine.is_empty() {
            let (tx, rx) = mpsc::channel();
            let (core, owner) = (core.clone(), painted.owner.clone());
            thread::spawn(move || {
                let answer = bridge::pane_snapshot(&core, &owner.pane, &owner.run).map(|mut v| {
                    v["ok"] = json!(true);
                    v
                });
                let _ = tx.send(answer);
            });
            Some((Instant::now(), rx))
        } else if self
            .mach(&painted.owner.machine)
            .is_some_and(|m| m.can("pane_snapshot_v1"))
        {
            let name = self.agent_in(id).unwrap().name.clone();
            self.request(
                &painted.owner.machine,
                json!({"op":"pane_snapshot_v1", "agent":name,
                "run":painted.owner.run}),
                None,
            )
            .map(|rx| (Instant::now(), rx))
        } else {
            self.say("History unavailable here; selecting this screen only");
            None
        };
        self.panes.get_mut(&id).unwrap().reading = Some(Reading {
            rows: painted.rows.clone(),
            area: painted.area,
            painted,
            top: 0,
            complete: false,
            pending,
            track: None,
        });
        true
    }

    pub(super) fn selection_at(&self, id: u32, column: u16, row: u16) -> Cell {
        let Some(p) = self.panes.get(&id) else {
            return (0, 0);
        };
        if let Some(r) = &p.reading {
            let y = usize::from(
                row.saturating_sub(p.inner.y)
                    .min(p.inner.height.saturating_sub(1)),
            );
            let x = usize::from(
                column
                    .saturating_sub(p.inner.x)
                    .min(r.painted.area.width.saturating_sub(1)),
            );
            ((r.top + y).min(r.rows.len().saturating_sub(1)), x)
        } else {
            let (r, c) = self.cell_at(id, column, row);
            (usize::from(r), usize::from(c))
        }
    }

    pub(super) fn click_cell(&self, id: u32, at: Cell) -> term::Cell {
        let reading = self.panes[&id].reading.as_ref().unwrap();
        (
            (at.0.saturating_sub(reading.top) + usize::from(reading.painted.origin)) as u16,
            at.1 as u16,
        )
    }

    pub(super) fn stop_pane_gesture(&mut self) {
        self.pane_gesture = None;
        self.press = None;
        self.cancel_track_intents();
        for p in self.panes.values_mut() {
            if let Some(r) = &mut p.reading {
                r.pending = None;
            }
        }
    }

    pub(super) fn cancel_track_intents(&mut self) {
        for p in self.panes.values_mut() {
            if p.reading.as_ref().is_some_and(|r| r.track.is_some()) {
                p.reading = None;
            }
        }
    }

    fn scroll_reading(&mut self, id: u32, top: usize) {
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        let Some(r) = &mut p.reading else { return };
        r.top = top.min(r.max_top(p.inner.height));
        if r.complete
            && r.top == r.max_top(p.inner.height)
            && !matches!(self.sel, Some((cell, _, _)) if cell == id)
            && self.pane_gesture.is_none()
        {
            p.reading = None;
            p.view.scroll = 0;
            p.view.next = None;
        }
    }

    fn rail_position(&mut self) {
        let Some(g) = &self.pane_gesture else { return };
        let Kind::Rail { grab } = g.kind else { return };
        let id = g.cell;
        let Some(p) = self.panes.get(&id) else { return };
        let Some(r) = p.reading.as_ref().filter(|r| r.complete) else {
            return;
        };
        let top = r.track_top(g.y, grab);
        self.scroll_reading(id, top);
    }

    pub(super) fn terminal_mouse(
        &mut self,
        core: &Core,
        m: &MouseEvent,
        hit: Option<&Hit>,
    ) -> bool {
        if let Some(id) = self.pane_gesture.as_ref().map(|g| g.cell)
            && !self.reading_valid(id)
        {
            self.invalidate_reading(id);
            if matches!(m.kind, MouseEventKind::Drag(_) | MouseEventKind::Up(_)) {
                return true;
            }
        }
        if matches!(
            m.kind,
            MouseEventKind::Down(_)
                | MouseEventKind::Drag(_)
                | MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
        ) {
            self.cancel_track_intents();
        }
        if self.modal.is_some() {
            self.stop_pane_gesture();
            self.pane_hover = None;
            return false;
        }
        let over = match hit {
            Some(Hit::Pane(id)) => Some(*id),
            _ => None,
        };
        if matches!(m.kind, MouseEventKind::Moved | MouseEventKind::Down(_)) {
            self.pane_hover = over.filter(|id| {
                self.panes.get(id).is_some_and(|p| {
                    p.painted.is_some() && m.column >= p.inner.right().saturating_sub(2)
                })
            });
        }
        if matches!(m.kind, MouseEventKind::Drag(MouseButton::Left)) && self.pane_gesture.is_some()
        {
            self.press = None;
            let g = self.pane_gesture.as_mut().unwrap();
            g.moved = true;
            (g.x, g.y) = (m.column, m.row);
            let id = g.cell;
            if matches!(g.kind, Kind::Selection) {
                if let Some((cell, a, _)) = self.sel.filter(|s| s.0 == id) {
                    self.sel = Some((cell, a, self.selection_at(id, m.column, m.row)));
                }
            } else {
                self.rail_position();
            }
            return true;
        }
        if matches!(m.kind, MouseEventKind::Up(_)) {
            let rail = self
                .pane_gesture
                .as_ref()
                .filter(|g| matches!(g.kind, Kind::Rail { .. }))
                .map(|g| g.cell);
            if let Some(id) = rail {
                let g = self.pane_gesture.as_ref().unwrap();
                if !g.moved
                    && self.panes[&id]
                        .reading
                        .as_ref()
                        .is_some_and(|r| r.pending.is_some())
                {
                    self.panes
                        .get_mut(&id)
                        .unwrap()
                        .reading
                        .as_mut()
                        .unwrap()
                        .track = Some(g.y);
                    self.pane_gesture = None;
                    self.press = None;
                    return true;
                }
                self.stop_pane_gesture();
                self.press = None;
                let top = self
                    .panes
                    .get(&id)
                    .and_then(|p| p.reading.as_ref())
                    .map_or(0, |r| r.top);
                self.scroll_reading(id, top);
                if self.panes[&id]
                    .reading
                    .as_ref()
                    .is_some_and(|r| !r.complete)
                {
                    self.panes.get_mut(&id).unwrap().reading = None;
                }
                return true;
            }
        }
        if let Some(id) = over {
            let p = &self.panes[&id];
            if matches!(m.kind, MouseEventKind::Down(MouseButton::Left))
                && p.painted.is_some()
                && m.column == p.inner.right()
                && p.inner.right() < p.outer.right()
            {
                self.stop_pane_gesture();
                self.sel = None;
                self.press = None;
                self.focus_pane(id);
                if !self.begin_reading(core, id) {
                    return true;
                }
                let p = &self.panes[&id];
                let grab = p.reading.as_ref().filter(|r| r.complete).and_then(|r| {
                    let (pos, len) = r.thumb(p.inner.height);
                    let y = usize::from(m.row.saturating_sub(p.inner.y));
                    (y >= pos && y < pos + len).then(|| y - pos)
                });
                self.pane_gesture = Some(Gesture {
                    kind: Kind::Rail { grab },
                    ..Gesture::selection(id, m.column, m.row)
                });
                self.rail_position();
                return true;
            }
            if matches!(
                m.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            ) && let Some(reading) = &p.reading
            {
                if self.pane_gesture.is_none()
                    && (p.view.alt || (!reading.complete && m.kind == MouseEventKind::ScrollDown))
                {
                    let alt = p.view.alt;
                    let p = self.panes.get_mut(&id).unwrap();
                    p.reading = None;
                    p.view.scroll = 0;
                    p.view.next = None;
                    self.sel = None;
                    return !alt;
                }
                self.sel = None;
                let top = reading.top;
                self.scroll_reading(
                    id,
                    if m.kind == MouseEventKind::ScrollUp {
                        top.saturating_sub(3)
                    } else {
                        top.saturating_add(3)
                    },
                );
                return true;
            }
        }
        false
    }

    pub(super) fn reading_due(&self) -> Duration {
        if self.pane_gesture.is_some()
            || self
                .panes
                .values()
                .any(|p| p.reading.as_ref().is_some_and(|r| r.pending.is_some()))
        {
            EDGE_EVERY
        } else {
            IDLE
        }
    }

    pub(super) fn drive_reading(&mut self) -> bool {
        let visible = self.visible();
        let mut dirty = false;
        let mut navigate = Vec::new();
        for id in self.panes.keys().copied().collect::<Vec<_>>() {
            if self.panes[&id].reading.is_some() && !self.reading_valid(id) {
                self.invalidate_reading(id);
                dirty = true;
                continue;
            }
            let p = self.panes.get_mut(&id).unwrap();
            let Some(r) = &mut p.reading else { continue };
            let resized = r.resize(p.inner);
            if !visible.contains(&id) || resized || self.modal.is_some() {
                r.pending = None;
                r.track = None;
                if self.pane_gesture.as_ref().is_some_and(|g| g.cell == id) {
                    self.pane_gesture = None;
                }
            }
            if let Some((at, rx)) = r.pending.take() {
                match rx.try_recv() {
                    Err(mpsc::TryRecvError::Empty) if at.elapsed() < Duration::from_secs(4) => {
                        r.pending = Some((at, rx))
                    }
                    answer => {
                        let shift = answer.ok().and_then(Result::ok).and_then(|v| r.extend(&v));
                        if let Some(shift) = shift {
                            if let Some((cell, a, b)) = &mut self.sel
                                && *cell == id
                            {
                                a.0 += shift;
                                b.0 += shift;
                            }
                            if let Some(y) = r.track.take() {
                                navigate.push((id, r.track_top(y, None)));
                            }
                        } else {
                            let track = r.track.take().is_some();
                            if track {
                                self.invalidate_reading(id);
                            }
                            self.say("History changed or unavailable; selecting this screen only");
                        }
                        dirty = true;
                    }
                }
            }
        }
        for (id, top) in navigate {
            self.scroll_reading(id, top);
        }
        self.rail_position();
        let Some(g) = &self.pane_gesture else {
            return dirty;
        };
        if !visible.contains(&g.cell) || self.sel.is_none() && matches!(g.kind, Kind::Selection) {
            self.stop_pane_gesture();
            return dirty;
        }
        if !matches!(g.kind, Kind::Selection) || Instant::now() < g.next {
            return dirty;
        }
        let (id, x, y) = (g.cell, g.x, g.y);
        self.pane_gesture.as_mut().unwrap().next = Instant::now() + EDGE_EVERY;
        let Some(p) = self.panes.get(&id) else {
            self.stop_pane_gesture();
            return dirty;
        };
        let Some(r) = &p.reading else { return dirty };
        if x < p.inner.x || x >= p.inner.right() {
            return dirty;
        }
        let top = if y <= p.inner.y {
            r.top.saturating_sub(1)
        } else if y >= p.inner.bottom().saturating_sub(1) {
            (r.top + 1).min(r.max_top(p.inner.height))
        } else {
            r.top
        };
        if top != r.top {
            self.scroll_reading(id, top);
            if let Some((cell, a, _)) = self.sel {
                self.sel = Some((cell, a, self.selection_at(id, x, y)));
            }
            dirty = true;
        }
        dirty
    }

    pub(super) fn render_rail(&self, f: &mut Frame, id: u32) {
        let Some(p) = self
            .panes
            .get(&id)
            .filter(|p| p.painted.is_some() && p.inner.right() < p.outer.right())
        else {
            return;
        };
        if self.pane_hover != Some(id)
            && !self
                .pane_gesture
                .as_ref()
                .is_some_and(|g| g.cell == id && matches!(g.kind, Kind::Rail { .. }))
        {
            return;
        }
        let h = usize::from(p.inner.height);
        let (pos, len) = p.reading.as_ref().map_or_else(
            || {
                let total = if p.view.alt {
                    h
                } else {
                    p.view.history + usize::from(p.view.size.1)
                };
                thumb(
                    total,
                    total.saturating_sub(h).saturating_sub(p.view.scroll),
                    p.inner.height,
                )
            },
            |r| r.thumb(p.inner.height),
        );
        for y in 0..h {
            let thumb = y >= pos && y < pos + len;
            f.buffer_mut()[(p.inner.right(), p.inner.y + y as u16)]
                .set_symbol(if thumb { "┃" } else { "│" })
                .set_style(
                    Style::default()
                        .fg(if thumb {
                            self.pal.accent
                        } else {
                            self.pal.border
                        })
                        .bg(self.pal.term_bg),
                );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn fixture() -> (App, u32, tempfile::TempDir, Core) {
        let mut app = super::super::tests::app_with(&["fixture-main"]);
        let project = Id::new("", "p");
        app.settle_tabs(&project);
        let id = app.focused();
        app.in_sidebar = false;
        let p = app.panes.get_mut(&id).unwrap();
        p.outer = Rect::new(0, 0, 11, 3);
        p.inner = Rect::new(0, 0, 10, 3);
        p.view.owner = (String::new(), "%1".into());
        p.view.run = Some("r".into());
        p.view.size = (10, 3);
        p.view.alt = true;
        p.view.rows = term::parse_capture("first\nmiddle\nlast");
        let mut terminal = Terminal::new(TestBackend::new(11, 3)).unwrap();
        terminal
            .draw(|f| app.render_pane(f, id, Rect::new(0, 0, 10, 3), &project, true))
            .unwrap();
        app.hits = vec![(Rect::new(0, 0, 11, 3), Hit::Pane(id))];
        let root = tempfile::tempdir().unwrap();
        let core = Core::new(root.path().join("state"), "/not/tmux".into()).unwrap();
        (app, id, root, core)
    }

    fn mouse(kind: MouseEventKind, x: u16, y: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn selection_freezes_the_painted_frame_before_a_new_view_is_drawn() {
        let (mut app, id, _root, core) = fixture();
        app.show(
            id,
            Screen {
                text: "new\noutput\narrived".into(),
                size: (10, 3),
                alt: true,
                ..Screen::default()
            },
        );
        app.mouse(&core, mouse(MouseEventKind::Down(MouseButton::Left), 1, 1));
        let r = app.panes[&id].reading.as_ref().unwrap();
        assert_eq!(
            term::selection_text(&r.rows, (0, 0), (2, 8)),
            "first\nmiddle\nlast"
        );
    }

    #[test]
    fn a_new_run_cannot_relabel_old_rows_or_start_a_mutable_selection() {
        let (mut app, id, _root, core) = fixture();
        app.agents[0].run = Some("replacement".into());
        app.record_painted(id, Rect::new(0, 0, 10, 3));
        assert!(app.panes[&id].painted.is_none());
        app.mouse(&core, mouse(MouseEventKind::Down(MouseButton::Left), 1, 1));
        assert!(app.sel.is_none());
        assert!(app.pane_gesture.is_none());
        assert!(app.panes[&id].reading.is_none());
        assert!(app.owner_changed(id));
    }

    #[test]
    fn extending_history_requires_the_entire_painted_window() {
        let (mut app, id, _root, core) = fixture();
        app.panes
            .get_mut(&id)
            .unwrap()
            .painted
            .as_mut()
            .unwrap()
            .alt = false;
        assert!(app.begin_reading(&core, id));
        let r = app.panes.get_mut(&id).unwrap().reading.as_mut().unwrap();
        r.pending = None;
        let answer = |text: &str| {
            json!({"ok":true,"complete":true,"pane":"%1","run":"r",
            "rows":text,"size":[10,3],"alt":false})
        };
        assert_eq!(r.extend(&answer("older\nfirst\nCHANGED\nlast")), None);
        assert_eq!(r.extend(&answer("older\nfirst\nmiddle\nlast")), Some(1));
        assert_eq!(r.top, 1);
    }

    #[test]
    fn release_and_focus_loss_discard_pending_history_answers() {
        for focus_loss in [false, true] {
            let (mut app, id, _root, core) = fixture();
            assert!(app.begin_reading(&core, id));
            let (tx, rx) = mpsc::channel();
            app.panes
                .get_mut(&id)
                .unwrap()
                .reading
                .as_mut()
                .unwrap()
                .pending = Some((Instant::now(), rx));
            app.pane_gesture = Some(Gesture::selection(id, 1, 1));
            if focus_loss {
                app.handle(&core, Event::FocusLost);
            } else {
                app.mouse(&core, mouse(MouseEventKind::Up(MouseButton::Left), 1, 1));
            }
            assert!(tx.send(Ok(json!({"ok":true}))).is_err());
            assert!(app.pane_gesture.is_none());
            assert!(app.typed.is_none());
        }
    }

    #[test]
    fn a_rail_drag_back_to_its_press_never_becomes_a_program_click() {
        let (mut app, id, _root, core) = fixture();
        app.panes.get_mut(&id).unwrap().view.mouse = true;
        app.panes.get_mut(&id).unwrap().view.sgr = true;
        app.mouse(&core, mouse(MouseEventKind::Down(MouseButton::Left), 10, 1));
        app.mouse(&core, mouse(MouseEventKind::Drag(MouseButton::Left), 10, 0));
        app.mouse(&core, mouse(MouseEventKind::Drag(MouseButton::Left), 10, 1));
        app.mouse(&core, mouse(MouseEventKind::Up(MouseButton::Left), 10, 1));
        assert!(app.typed.is_none());
        assert!(app.sel.is_none());
        assert!(app.pane_gesture.is_none());
    }

    #[test]
    fn a_released_alternate_selection_returns_the_wheel_to_the_program() {
        let (mut app, id, _root, core) = fixture();
        assert!(app.begin_reading(&core, id));
        app.sel = Some((id, (0, 0), (1, 1)));
        app.mouse(&core, mouse(MouseEventKind::ScrollUp, 2, 1));
        assert!(app.panes[&id].reading.is_none());
        assert!(app.sel.is_none());
        let input = app.typed.as_ref().unwrap();
        assert!(!input.typing);
        assert_eq!(input.keys, vec![(false, "Up".into()); 3]);
    }

    #[test]
    fn snapshot_selection_indices_do_not_wrap_at_u16() {
        let (mut app, id, _root, core) = fixture();
        assert!(app.begin_reading(&core, id));
        let r = app.panes.get_mut(&id).unwrap().reading.as_mut().unwrap();
        let mut rows = vec![Vec::new(); 65_540];
        rows[65_537] = term::parse_capture("한글 e\u{301}").remove(0);
        r.rows = Arc::new(rows);
        r.top = 65_536;
        assert_eq!(app.selection_at(id, 0, 1), (65_537, 0));
        let r = app.panes[&id].reading.as_ref().unwrap();
        assert_eq!(
            term::selection_text(&r.rows, (65_537, 0), (65_537, 6)),
            "한글 e\u{301}"
        );
    }

    #[test]
    fn a_settled_resize_allows_a_fresh_edge_drag_without_remapping_selected_text() {
        let (mut app, id, _root, core) = fixture();
        assert!(app.begin_reading(&core, id));
        let r = app.panes.get_mut(&id).unwrap().reading.as_mut().unwrap();
        r.rows = Arc::new(term::parse_capture("0\n1\n2\n3\n4\n5\n6\n7\n8\n9"));
        r.top = 5;
        r.complete = true;
        app.sel = Some((id, (5, 0), (6, 0)));
        app.panes.get_mut(&id).unwrap().inner.height = 4;
        app.drive_reading();
        assert_eq!(app.sel, Some((id, (5, 0), (6, 0))));
        app.mouse(&core, mouse(MouseEventKind::Down(MouseButton::Left), 1, 1));
        app.mouse(&core, mouse(MouseEventKind::Drag(MouseButton::Left), 1, 0));
        app.pane_gesture.as_mut().unwrap().next = Instant::now() - EDGE_EVERY;
        app.drive_reading();
        assert!(app.panes[&id].reading.as_ref().unwrap().top < 5);
    }

    #[test]
    fn a_taller_viewport_clamps_the_frozen_window_to_its_rows() {
        let (mut app, id, _root, core) = fixture();
        assert!(app.begin_reading(&core, id));
        let r = app.panes.get_mut(&id).unwrap().reading.as_mut().unwrap();
        r.rows = Arc::new(term::parse_capture("0\n1\n2\n3\n4\n5\n6\n7\n8\n9"));
        r.top = 7;
        r.complete = true;
        app.panes.get_mut(&id).unwrap().inner.height = 20;
        app.drive_reading();
        assert_eq!(app.panes[&id].reading.as_ref().unwrap().top, 0);
    }

    #[test]
    fn a_live_rail_uses_the_normal_scroll_offset_and_no_alternate_history() {
        for alt in [false, true] {
            let (mut app, id, _root, _core) = fixture();
            let p = app.panes.get_mut(&id).unwrap();
            p.view.alt = alt;
            p.view.history = 100;
            p.view.scroll = if alt { 0 } else { 100 };
            app.pane_hover = Some(id);
            let mut terminal = Terminal::new(TestBackend::new(11, 3)).unwrap();
            terminal.draw(|f| app.render_rail(f, id)).unwrap();
            let b = terminal.backend().buffer();
            assert_eq!(b[(10, 0)].symbol(), "┃");
            assert_eq!(b[(10, 2)].symbol(), if alt { "┃" } else { "│" });
        }
    }

    #[test]
    fn a_focus_only_click_does_not_leave_a_read_freeze() {
        let (mut app, id, _root, core) = fixture();
        app.in_sidebar = true;
        app.mouse(&core, mouse(MouseEventKind::Down(MouseButton::Left), 1, 1));
        app.mouse(&core, mouse(MouseEventKind::Up(MouseButton::Left), 1, 1));
        assert!(app.panes[&id].reading.is_none());
        assert!(app.typed.is_none());
    }

    #[test]
    fn replacing_a_run_between_draw_and_release_cannot_copy_or_click_the_new_run() {
        for drag in [false, true] {
            let (mut app, id, _root, core) = fixture();
            let p = app.panes.get_mut(&id).unwrap();
            p.view.mouse = true;
            p.view.sgr = true;
            app.mouse(&core, mouse(MouseEventKind::Down(MouseButton::Left), 1, 1));
            if drag {
                app.mouse(&core, mouse(MouseEventKind::Drag(MouseButton::Left), 4, 1));
            }
            app.agents[0].run = Some("new-run".into());
            app.panes.get_mut(&id).unwrap().view.run = Some("new-run".into());
            app.show(
                id,
                Screen {
                    text: "NEW\nSECRET\nROWS".into(),
                    size: (10, 3),
                    alt: true,
                    mouse: true,
                    sgr: true,
                    ..Screen::default()
                },
            );
            let mut terminal = Terminal::new(TestBackend::new(11, 3)).unwrap();
            terminal
                .draw(|f| app.render_pane(f, id, Rect::new(0, 0, 10, 3), &Id::new("", "p"), true))
                .unwrap();
            assert!(
                app.sel.is_none(),
                "render must invalidate before clipboard consumption"
            );
            app.mouse(&core, mouse(MouseEventKind::Up(MouseButton::Left), 4, 1));
            assert!(app.typed.is_none());
            assert!(app.pane_gesture.is_none());
        }
    }

    #[test]
    fn a_quick_track_click_can_finish_once_after_a_validated_queued_answer() {
        let (mut app, id, _root, core) = fixture();
        assert!(app.begin_reading(&core, id));
        let (tx, rx) = mpsc::channel();
        let r = app.panes.get_mut(&id).unwrap().reading.as_mut().unwrap();
        r.painted.alt = false;
        r.pending = Some((Instant::now(), rx));
        app.pane_gesture = Some(Gesture {
            kind: Kind::Rail { grab: None },
            ..Gesture::selection(id, 10, 0)
        });
        app.mouse(&core, mouse(MouseEventKind::Up(MouseButton::Left), 10, 0));
        assert!(
            tx.send(Ok(json!({"ok":true,"complete":true,"pane":"%1","run":"r",
            "rows":"older\nfirst\nmiddle\nlast","size":[10,3],"alt":false})))
                .is_ok()
        );
        app.drive_reading();
        assert_eq!(app.panes[&id].reading.as_ref().unwrap().top, 0);
        assert!(app.pane_gesture.is_none());
        assert!(app.typed.is_none());
        assert!(!app.drive_reading());
    }

    #[test]
    fn covered_notice_cells_cannot_start_a_session_selection() {
        for sized in [false, true] {
            let (mut app, id, _root, core) = fixture();
            let p = app.panes.get_mut(&id).unwrap();
            p.view.alt = false;
            p.view.scroll = usize::from(!sized);
            if sized {
                p.view.size = (20, 5);
            }
            let mut terminal = Terminal::new(TestBackend::new(11, 3)).unwrap();
            terminal
                .draw(|f| app.render_pane(f, id, Rect::new(0, 0, 10, 3), &Id::new("", "p"), true))
                .unwrap();
            assert_ne!(terminal.backend().buffer()[(0, 0)].symbol(), "f");
            app.mouse(&core, mouse(MouseEventKind::Down(MouseButton::Left), 1, 0));
            assert!(app.sel.is_none());
            assert!(app.pane_gesture.is_none());
        }
    }

    #[test]
    fn a_finite_track_intent_is_cancelled_by_the_next_input() {
        let (mut app, id, _root, core) = fixture();
        assert!(app.begin_reading(&core, id));
        let (tx, rx) = mpsc::channel();
        app.panes
            .get_mut(&id)
            .unwrap()
            .reading
            .as_mut()
            .unwrap()
            .pending = Some((Instant::now(), rx));
        app.pane_gesture = Some(Gesture {
            kind: Kind::Rail { grab: None },
            ..Gesture::selection(id, 10, 0)
        });
        app.mouse(&core, mouse(MouseEventKind::Up(MouseButton::Left), 10, 0));
        app.mouse(&core, mouse(MouseEventKind::Down(MouseButton::Left), 1, 1));
        assert!(tx.send(Ok(json!({"ok":true}))).is_err());
        assert!(app.panes[&id].reading.as_ref().unwrap().track.is_none());
        assert!(app.typed.is_none());
    }

    #[test]
    fn old_connection_generations_and_resized_acquisitions_cannot_extend_a_reading() {
        for resized in [false, true] {
            let (mut app, id, _root, core) = fixture();
            assert!(app.begin_reading(&core, id));
            let (tx, rx) = mpsc::channel();
            let r = app.panes.get_mut(&id).unwrap().reading.as_mut().unwrap();
            r.pending = Some((Instant::now(), rx));
            if resized {
                app.panes.get_mut(&id).unwrap().inner.width -= 1;
            } else {
                r.painted.owner.generation += 1;
            }
            tx.send(Ok(json!({"ok":true,"complete":true,"rows":"unrelated"})))
                .unwrap();
            app.drive_reading();
            assert!(
                app.panes[&id]
                    .reading
                    .as_ref()
                    .is_none_or(|r| !r.complete && r.pending.is_none())
            );
        }
    }

    #[test]
    fn paste_and_a_neighbor_document_wheel_cancel_only_released_track_intents() {
        for paste in [false, true] {
            let (mut app, id, _root, core) = fixture();
            let doc = app.split(Dir::Right).unwrap();
            app.panes.get_mut(&doc).unwrap().doc =
                Some(DocCell::listing(Id::new("", "p"), &app.pal));
            app.focus_pane(id);
            app.hits.push((Rect::new(20, 0, 10, 3), Hit::Pane(doc)));
            assert!(app.begin_reading(&core, id));
            let (tx, rx) = mpsc::channel();
            app.panes
                .get_mut(&id)
                .unwrap()
                .reading
                .as_mut()
                .unwrap()
                .pending = Some((Instant::now(), rx));
            app.pane_gesture = Some(Gesture {
                kind: Kind::Rail { grab: None },
                ..Gesture::selection(id, 10, 0)
            });
            app.mouse(&core, mouse(MouseEventKind::Up(MouseButton::Left), 10, 0));
            let event = if paste {
                Event::Paste("new input".into())
            } else {
                Event::Mouse(mouse(MouseEventKind::ScrollDown, 21, 1))
            };
            app.handle(&core, event);
            assert!(tx.send(Ok(json!({"ok":true}))).is_err());
            assert!(app.panes[&id].reading.is_none());
        }
    }

    #[test]
    fn a_plain_click_in_a_cropped_alternate_screen_keeps_its_source_row() {
        let (mut app, id, _root, core) = fixture();
        let p = app.panes.get_mut(&id).unwrap();
        p.view.rows = term::parse_capture("zero\none\ntwo\nthree\nfour");
        p.view.size = (10, 5);
        p.view.mouse = true;
        p.view.sgr = true;
        let mut terminal = Terminal::new(TestBackend::new(11, 3)).unwrap();
        terminal
            .draw(|f| app.render_pane(f, id, Rect::new(0, 0, 10, 3), &Id::new("", "p"), true))
            .unwrap();
        app.mouse(&core, mouse(MouseEventKind::Down(MouseButton::Left), 1, 1));
        app.mouse(&core, mouse(MouseEventKind::Up(MouseButton::Left), 1, 1));
        assert_eq!(
            app.typed.as_ref().unwrap().keys,
            vec![(true, "\u{1b}[<0;2;4M\u{1b}[<0;2;4m".into())]
        );
    }

    #[test]
    fn a_released_screen_only_normal_selection_returns_live_on_downward_wheel() {
        let (mut app, id, _root, core) = fixture();
        assert!(app.begin_reading(&core, id));
        app.panes.get_mut(&id).unwrap().view.alt = false;
        app.sel = Some((id, (0, 0), (1, 1)));
        app.mouse(&core, mouse(MouseEventKind::ScrollDown, 2, 1));
        assert!(app.panes[&id].reading.is_none());
        assert!(app.sel.is_none());
        assert!(app.typed.is_none());
    }

    #[test]
    fn pasting_after_a_released_selection_leaves_the_focused_terminal_live() {
        let (mut app, id, _root, core) = fixture();
        assert!(app.begin_reading(&core, id));
        app.sel = Some((id, (0, 0), (1, 1)));
        app.handle(&core, Event::Paste("exact paste".into()));
        assert!(app.panes[&id].reading.is_none());
        assert!(app.sel.is_none());
    }

    #[test]
    fn escape_closes_a_modal_while_a_reading_is_retained() {
        let (mut app, id, _root, core) = fixture();
        assert!(app.begin_reading(&core, id));
        app.modal = Some(Modal::Help);
        app.handle(
            &core,
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        );
        assert!(app.modal.is_none());
        assert!(app.panes[&id].reading.is_none());
    }
    #[test]
    fn held_native_pointer_blocks_update_restart_until_release() {
        let mut held = Vec::new();
        let mut released = Vec::new();
        for rail in [false, true] {
            let (mut app, id, _root, core) = fixture();
            assert!(app.begin_reading(&core, id));
            app.updated = true;
            app.start = Some((
                std::env::current_exe().unwrap(),
                std::env::args_os().collect(),
            ));
            app.last_input = Instant::now() - UPDATE_QUIET - Duration::from_millis(1);
            app.press = None;
            app.sel = (!rail).then_some((id, (0, 0), (1, 1)));
            app.pane_gesture = Some(Gesture {
                kind: if rail {
                    Kind::Rail { grab: None }
                } else {
                    Kind::Selection
                },
                ..Gesture::selection(id, 1, 0)
            });
            held.push(app.restart_due());
            app.stop_pane_gesture();
            released.push(app.restart_due());
        }
        assert_eq!(released, vec![true, true], "released controls");
        assert_eq!(held, vec![false, false], "held selection and rail");
    }
}
