//! The tabs of one project: an ordered list, each with a name, a pin and a layout of one to four
//! cells. Nothing here knows what a cell shows (an agent, a document, a terminal), so the rules
//! for room, moving and removing can be tested without a terminal.
use super::layout::{Dir, Side, Tree};
use ratatui::layout::Rect;
use std::collections::HashSet;

/// The name of the tabs new workers start in: `workers 1`, `workers 2`, …
pub const WORKERS: &str = "workers";

#[derive(Clone, Debug, PartialEq)]
pub enum Carry {
    Pane(u32),
    Tab(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Drop {
    Tab(String),
    Pane(u32, Option<Side>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Tab {
    /// Names the tab in the shared layout, the same on every device.
    pub id: String,
    pub name: String,
    /// A pinned tab is never changed by an agent.
    pub pinned: bool,
    pub tree: Tree<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Tabs {
    /// Never empty.
    pub list: Vec<Tab>,
    pub active: usize,
    /// The agents (by name) that have had a place here, so one the person closed is not put back.
    pub placed: HashSet<String>,
    /// Agents whose cell the person closed: they are not put back (an agent in `placed` that is in
    /// no cell and is not in this set lost its cell some other way, and is placed again).
    pub closed: HashSet<String>,
    /// The registration id of each name in `placed` and `closed`, as last seen: a session added
    /// later under one of those names is another session, and gets its own place.
    pub ids: std::collections::HashMap<String, String>,
    /// The last `pctl place` request and, by document, the last `--open` ask acted on, so that
    /// of several apps showing the project the first to act does and the others see it done.
    pub applied_places: u64,
    pub opens: std::collections::HashMap<String, u64>,
    /// The main (its registration id) the tabs were last arranged for. Setting a main elsewhere
    /// than this one makes the first app that sees it re-place by role, once.
    pub main: Option<String>,
    /// The tabs were made from the project's agents (or come from the file). Until then there is
    /// one empty cell.
    pub settled: bool,
}

impl Tab {
    pub fn new(name: &str, tree: Tree<u32>) -> Self {
        Self {
            id: crate::id(),
            name: name.into(),
            pinned: false,
            tree,
        }
    }
}

impl Tabs {
    pub fn new(name: &str, cell: u32) -> Self {
        Self {
            list: vec![Tab::new(name, Tree::new(cell))],
            active: 0,
            placed: HashSet::new(),
            closed: HashSet::new(),
            ids: Default::default(),
            applied_places: 0,
            opens: Default::default(),
            main: None,
            settled: false,
        }
    }
    pub fn tab(&self) -> &Tab {
        &self.list[self.active.min(self.list.len() - 1)]
    }
    pub fn tab_mut(&mut self) -> &mut Tab {
        let i = self.active.min(self.list.len() - 1);
        &mut self.list[i]
    }
    /// Every cell of every tab, in tab order.
    pub fn cells(&self) -> Vec<u32> {
        self.list
            .iter()
            .flat_map(|t| t.tree.leaves().into_iter().copied())
            .collect()
    }
    /// The tab and the cell's index in it.
    pub fn locate(&self, cell: u32) -> Option<(usize, usize)> {
        self.list.iter().enumerate().find_map(|(t, tab)| {
            let i = tab.tree.leaves().iter().position(|c| **c == cell)?;
            Some((t, i))
        })
    }
    /// A new tab with this cell, at `at` (the end when past it). Its index.
    pub fn insert_tab(&mut self, at: usize, name: &str, cell: u32) -> usize {
        let at = at.min(self.list.len());
        self.list.insert(at, Tab::new(name, Tree::new(cell)));
        if self.active >= at {
            self.active += 1;
        }
        at
    }
    /// Tab `from` goes to place `to`; the tab on screen stays the same one.
    pub fn move_tab(&mut self, from: usize, to: usize) {
        if from >= self.list.len() || to >= self.list.len() || from == to {
            return;
        }
        let on_screen = self.tab().id.clone();
        let tab = self.list.remove(from);
        self.list.insert(to, tab);
        self.active = self
            .list
            .iter()
            .position(|t| t.id == on_screen)
            .unwrap_or(0);
    }
    /// Tab `t` becomes the first; the tab on screen stays the same one.
    pub fn move_to_front(&mut self, t: usize) {
        if t == 0 || t >= self.list.len() {
            return;
        }
        let tab = self.list.remove(t);
        self.list.insert(0, tab);
        if self.active == t {
            self.active = 0;
        } else if self.active < t {
            self.active += 1;
        }
    }
    /// The cell joins tab `t` where there is room. False when the tab holds four.
    pub fn add_cell(&mut self, t: usize, cell: u32, area: Rect) -> bool {
        self.list
            .get_mut(t)
            .is_some_and(|tab| tab.tree.add(cell, area).is_some())
    }
    /// One personal move. All refusal checks precede any change to a tree.
    pub fn dock(&mut self, carry: &Carry, target: &Drop, area: Rect) -> Result<bool, &'static str> {
        let (from, picked, group) = match carry {
            Carry::Pane(cell) => {
                let (t, _) = self.locate(*cell).ok_or("The source pane was closed")?;
                (t, *cell, Tree::new(*cell))
            }
            Carry::Tab(id) => {
                let t = self
                    .list
                    .iter()
                    .position(|t| &t.id == id)
                    .ok_or("The source tab was closed")?;
                (t, *self.list[t].tree.focused(), self.list[t].tree.clone())
            }
        };
        let (to, anchor, side) = match target {
            Drop::Tab(id) => (
                self.list
                    .iter()
                    .position(|t| &t.id == id)
                    .ok_or("The target tab was closed")?,
                None,
                None,
            ),
            Drop::Pane(cell, side) => (
                self.locate(*cell).ok_or("The target pane was closed")?.0,
                Some(*cell),
                *side,
            ),
        };
        if anchor == Some(picked)
            || (from == to && (matches!(carry, Carry::Tab(_)) || matches!(target, Drop::Tab(_))))
        {
            return Ok(false);
        }
        if let (Carry::Pane(cell), Some(anchor), None) = (carry, anchor, side) {
            let i = self.locate(*cell).expect("source checked").1;
            let j = self.locate(anchor).expect("target checked").1;
            self.list[from].tree.replace(i, anchor);
            self.list[to].tree.replace(j, *cell);
            self.active = to;
            self.list[to].tree.focus = j;
            return Ok(true);
        }
        if self.list[to].tree.len() + if from == to { 0 } else { group.len() } > 4 {
            return Err("A tab holds at most four panes");
        }
        if from == to && self.list[from].tree.len() == 1 {
            return Ok(false);
        }
        let target_tab = self.list[to].id.clone();
        match carry {
            Carry::Pane(cell) => {
                self.remove_cell(*cell);
            }
            Carry::Tab(_) => self.remove_tab(from),
        }
        let to = self
            .list
            .iter()
            .position(|t| t.id == target_tab)
            .expect("target tab stays");
        let tree = &mut self.list[to].tree;
        if let (Some(anchor), Some(side)) = (anchor, side) {
            let at = tree
                .leaves()
                .iter()
                .position(|c| **c == anchor)
                .expect("target pane stays");
            tree.dock(at, side, group);
        } else {
            for cell in group.leaves() {
                tree.add_beside(tree.len() - 1, *cell, area);
            }
        }
        tree.focus = tree
            .leaves()
            .iter()
            .position(|c| **c == picked)
            .expect("moved pane is present");
        tree.zoomed = false;
        self.active = to;
        Ok(true)
    }

    /// A new main owns the first tab alone; every other cell retains its identity and layout.
    pub fn promote_main(&mut self, cell: u32, key: &str) -> bool {
        if self.main.as_deref() == Some(key) {
            return false;
        }
        let Some((from, _)) = self.locate(cell) else {
            return false;
        };
        let before = self.list.clone();
        let focus = *self.tab().tree.focused();
        let alone = self.list[from].tree.len() == 1;
        for i in 0..self.list.len() {
            if self.list[i].name == "main" && !(alone && i == from) {
                self.list[i].name = self.next_tab_name();
            }
        }
        if alone {
            self.list[from].name = "main".into();
            self.move_to_front(from);
        } else {
            self.remove_cell(cell);
            self.insert_tab(0, "main", cell);
            self.list[0].id = format!("{key}-main");
            while self.list[1..].iter().any(|t| t.id == self.list[0].id) {
                self.list[0].id.push('+');
            }
        }
        self.main = Some(key.into());
        if let Some((tab, at)) = self.locate(focus) {
            self.active = tab;
            self.list[tab].tree.focus = at;
        }
        self.list != before
    }
    /// The cell joins tab `t` next to `anchor`. False when the tab holds four.
    pub fn add_beside(&mut self, t: usize, anchor: u32, cell: u32, area: Rect) -> bool {
        self.add_beside_as(t, anchor, cell, area, false)
    }
    /// `add_beside` for a document an agent asked for (`Tree::add_doc_beside`).
    pub fn add_doc_beside(&mut self, t: usize, anchor: u32, cell: u32, area: Rect) -> bool {
        self.add_beside_as(t, anchor, cell, area, true)
    }
    fn add_beside_as(&mut self, t: usize, anchor: u32, cell: u32, area: Rect, doc: bool) -> bool {
        let Some(tab) = self.list.get_mut(t) else {
            return false;
        };
        let at = tab.tree.leaves().iter().position(|c| **c == anchor);
        match (at, doc) {
            (Some(at), true) => tab.tree.add_doc_beside(at, cell, area).is_some(),
            (Some(at), false) => tab.tree.add_beside(at, cell, area).is_some(),
            (None, _) => tab.tree.add(cell, area).is_some(),
        }
    }
    /// Take the cell out of its tab. A tab left without cells goes, unless it is the only one
    /// (then false and nothing changes).
    pub fn remove_cell(&mut self, cell: u32) -> bool {
        let Some((t, i)) = self.locate(cell) else {
            return false;
        };
        if self.list[t].tree.len() > 1 {
            return self.list[t].tree.close(i).is_some();
        }
        if self.list.len() < 2 {
            return false;
        }
        self.remove_tab(t);
        true
    }
    /// Take tab `t` off (never the last one); the tab on screen stays the same one, or the
    /// neighbour when it was that one.
    pub fn remove_tab(&mut self, t: usize) {
        if self.list.len() < 2 || t >= self.list.len() {
            return;
        }
        self.list.remove(t);
        if self.active > t || self.active == self.list.len() {
            self.active -= 1;
        }
    }
    /// The first workers tab an agent may use that has room for one more cell.
    pub fn workers_room(&self) -> Option<usize> {
        self.list
            .iter()
            .position(|t| workers_number(&t.name).is_some() && !t.pinned && t.tree.len() < 4)
    }
    /// Pack the selected workers tabs, keeping their ids and every cell id. Other tabs stay put.
    pub fn pack_workers(&mut self, selected: &HashSet<String>, cells: &[u32]) -> bool {
        let before = self.list.clone();
        let active = self.tab().id.clone();
        let mut groups = cells.chunks(4);
        let mut gone = HashSet::new();
        for tab in self
            .list
            .iter_mut()
            .filter(|t| selected.contains(&t.id) && !t.pinned && workers_number(&t.name).is_some())
        {
            let Some(group) = groups.next() else {
                gone.insert(tab.id.clone());
                continue;
            };
            let focused = *tab.tree.focused();
            let mut tree = Tree::new(group[0]);
            if group.len() == 4 {
                tree.split(Dir::Down, group[2]);
                tree.focus = 0;
                tree.split(Dir::Right, group[1]);
                tree.focus = 2;
                tree.split(Dir::Right, group[3]);
            } else if group.len() >= 2 {
                tree.split(Dir::Right, group[1]);
                if group.len() == 3 {
                    tree.split(Dir::Down, group[2]);
                }
            }
            tree.focus = tree
                .leaves()
                .iter()
                .position(|n| **n == focused)
                .unwrap_or(0);
            tab.tree = tree;
        }
        if gone.len() == self.list.len() {
            gone.remove(&self.list[0].id);
        }
        self.list.retain(|t| !gone.contains(&t.id));
        self.active = self
            .list
            .iter()
            .position(|t| t.id == active)
            .unwrap_or_else(|| self.active.min(self.list.len() - 1));
        self.list != before
    }
    /// `workers N` with the smallest N no tab has.
    pub fn next_workers_name(&self) -> String {
        let n = (1..)
            .find(|n| {
                !self
                    .list
                    .iter()
                    .any(|t| workers_number(&t.name) == Some(*n))
            })
            .unwrap_or(1);
        format!("{WORKERS} {n}")
    }
    /// Two tabs made at once by two apps can both be `workers N`: the later one takes the next free
    /// number. Whether a tab was renamed.
    pub fn rename_duplicate_workers(&mut self) -> bool {
        let mut renamed = false;
        for i in 1..self.list.len() {
            let name = self.list[i].name.clone();
            if workers_number(&name).is_some() && self.list[..i].iter().any(|t| t.name == name) {
                self.list[i].name = self.next_workers_name();
                renamed = true;
            }
        }
        renamed
    }
    /// A name for a tab the person makes: `tab N` with the smallest N no tab has.
    pub fn next_tab_name(&self) -> String {
        let n = (1..)
            .find(|n| !self.list.iter().any(|t| t.name == format!("tab {n}")))
            .unwrap_or(1);
        format!("tab {n}")
    }
}

/// N of a tab named `workers N`.
pub fn workers_number(name: &str) -> Option<u32> {
    name.strip_prefix(WORKERS)?.strip_prefix(' ')?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_a_pane_on_its_own_tab_is_a_noop() {
        let mut tabs = Tabs::new("notes", 1);
        tabs.add_cell(0, 2, area());
        let before = tabs.clone();
        let tab = tabs.list[0].id.clone();
        assert_eq!(
            tabs.dock(&Carry::Pane(1), &Drop::Tab(tab), area()),
            Ok(false)
        );
        assert_eq!(tabs, before);
    }
    #[test]
    fn an_already_lone_front_main_records_its_key_without_reporting_a_move() {
        let mut tabs = Tabs::new("main", 1);
        assert!(!tabs.promote_main(1, "registered-main"));
        assert_eq!(tabs.main.as_deref(), Some("registered-main"));
    }

    #[test]
    fn docking_edges_and_centres_preserves_cells_and_focus() {
        for side in [Side::Left, Side::Right, Side::Up, Side::Down] {
            let mut tabs = Tabs::new("source", 1);
            tabs.insert_tab(1, "target", 2);
            assert_eq!(
                tabs.dock(&Carry::Pane(1), &Drop::Pane(2, Some(side)), area()),
                Ok(true)
            );
            assert_eq!(tabs.list.len(), 1, "the empty source tab goes");
            assert_eq!(*tabs.tab().tree.focused(), 1);
            let geometry = tabs.tab().tree.geometry(area());
            let pos = |cell| geometry.cells[tabs.locate(cell).unwrap().1].1;
            match side {
                Side::Left => assert!(pos(1).x < pos(2).x),
                Side::Right => assert!(pos(1).x > pos(2).x),
                Side::Up => assert!(pos(1).y < pos(2).y),
                Side::Down => assert!(pos(1).y > pos(2).y),
            }
            let doc = tabs.tab().tree.to_json(&|c| serde_json::json!({"cell": c}));
            let restored =
                Tree::from_json(&doc, &mut |v| Some(v["cell"].as_u64()? as u32)).unwrap();
            assert_eq!(restored.to_json(&|c| serde_json::json!({"cell": c})), doc);
            assert_eq!(
                tabs.dock(&Carry::Pane(1), &Drop::Pane(2, None), area()),
                Ok(true)
            );
            assert_eq!(*tabs.tab().tree.focused(), 1);
        }
    }

    #[test]
    fn a_group_docks_as_a_block_and_a_full_tab_refusal_is_atomic() {
        let mut tabs = Tabs::new("source", 1);
        tabs.add_cell(0, 2, area());
        tabs.list[0].tree.set_ratio(&[], 650);
        let source = tabs.list[0].id.clone();
        let group = tabs.list[0].tree.to_json(&|c| serde_json::json!(c));
        tabs.insert_tab(1, "target", 3);
        assert_eq!(
            tabs.dock(
                &Carry::Tab(source),
                &Drop::Pane(3, Some(Side::Left)),
                area()
            ),
            Ok(true)
        );
        let tree = tabs.tab().tree.to_json(&|c| serde_json::json!(c));
        assert_eq!(
            tree["tree"]["a"], group["tree"],
            "internal ratios and order survive"
        );
        tabs.insert_tab(1, "extra", 4);
        tabs.add_cell(1, 5, area());
        let extra = tabs.list[1].id.clone();
        let before = tabs.clone();
        assert!(
            tabs.dock(&Carry::Tab(extra), &Drop::Pane(3, None), area())
                .is_err()
        );
        assert_eq!(tabs, before, "over-capacity changes nothing");
        assert_eq!(
            tabs.dock(&Carry::Pane(4), &Drop::Pane(3, None), area()),
            Ok(true),
            "swapping does not add a cell"
        );
        assert_eq!(*tabs.tab().tree.focused(), 4);
    }

    #[test]
    fn a_group_centre_drop_joins_and_same_tab_edges_work_at_capacity() {
        let mut tabs = Tabs::new("source", 1);
        tabs.add_cell(0, 2, area());
        let source = tabs.list[0].id.clone();
        tabs.insert_tab(1, "target", 3);
        tabs.add_cell(1, 4, area());
        assert_eq!(
            tabs.dock(&Carry::Tab(source), &Drop::Pane(3, None), area()),
            Ok(true)
        );
        assert_eq!(tabs.cells(), [3, 4, 1, 2]);
        assert_eq!(
            tabs.dock(&Carry::Pane(2), &Drop::Pane(3, Some(Side::Up)), area()),
            Ok(true)
        );
        let mut cells = tabs.cells();
        cells.sort();
        assert_eq!(cells, [1, 2, 3, 4]);
    }

    #[test]
    fn a_new_main_is_isolated_once_even_when_pinned_and_focus_follows_its_cell() {
        for focus in [1, 2, 3] {
            let mut tabs = Tabs::new("main", 1);
            tabs.add_cell(0, 2, area());
            tabs.insert_tab(1, "notes", 3);
            tabs.list[0].pinned = true;
            let (t, at) = tabs.locate(focus).unwrap();
            tabs.active = t;
            tabs.list[t].tree.focus = at;
            assert!(tabs.promote_main(2, "registration"));
            assert_eq!(tabs.list[0].name, "main");
            assert_eq!(tabs.list[0].tree.leaves(), [&2]);
            assert_eq!(*tabs.tab().tree.focused(), focus);
            let before = tabs.clone();
            assert!(!tabs.promote_main(2, "registration"));
            assert_eq!(tabs, before);
        }
    }

    #[test]
    fn packed_workers_are_a_row_ordered_grid_and_keep_tab_and_cell_ids() {
        let mut tabs = Tabs::new("workers 1", u32::MAX);
        tabs.add_cell(0, 0, area());
        tabs.add_cell(0, 1, area());
        tabs.insert_tab(1, "workers 2", 2);
        tabs.insert_tab(2, "workers 3", 3);
        let ids: Vec<_> = tabs.list.iter().map(|t| t.id.clone()).collect();
        let selected = ids.iter().cloned().collect();
        let cells = [u32::MAX, 0, 1, 2, 3];
        assert!(tabs.pack_workers(&selected, &cells));
        assert_eq!(
            tabs.list.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
            ids[..2]
        );
        assert_eq!(tabs.cells(), cells);
        let g = tabs.list[0].tree.geometry(Rect::new(0, 0, 100, 40));
        assert_eq!(g.cells[0].1.y, g.cells[1].1.y);
        assert_eq!(g.cells[2].1.y, g.cells[3].1.y);
        assert!(g.cells[1].1.x > g.cells[0].1.x && g.cells[2].1.y > g.cells[0].1.y);
        assert!(!tabs.pack_workers(&selected, &cells));
    }

    fn area() -> Rect {
        Rect::new(0, 0, 101, 40)
    }

    #[test]
    fn a_tab_takes_four_cells_and_refuses_the_fifth() {
        let mut t = Tabs::new("main", 0);
        for c in 1..4 {
            assert!(t.add_cell(0, c, area()));
        }
        assert!(!t.add_cell(0, 9, area()), "a fifth cell is refused");
        assert_eq!(t.cells(), vec![0, 3, 1, 2]);
        assert_eq!(t.locate(2), Some((0, 3)));
    }

    #[test]
    fn taking_out_the_last_cell_of_a_tab_drops_the_tab_but_never_the_only_one() {
        let mut t = Tabs::new("main", 0);
        t.insert_tab(1, "workers 1", 1);
        t.insert_tab(2, "workers 2", 2);
        t.active = 2;
        assert!(t.remove_cell(1));
        assert_eq!(t.list.len(), 2);
        assert_eq!((t.active, t.tab().name.as_str()), (1, "workers 2"));
        assert!(t.remove_cell(2));
        assert_eq!((t.active, t.list.len()), (0, 1));
        assert!(!t.remove_cell(0), "the last cell of the last tab stays");
    }

    #[test]
    fn workers_tabs_are_numbered_and_filled_in_order_and_a_pinned_one_is_skipped() {
        let mut t = Tabs::new("main", 0);
        assert_eq!(t.next_workers_name(), "workers 1");
        assert_eq!(t.workers_room(), None);
        t.insert_tab(1, "workers 1", 1);
        t.insert_tab(2, "workers 2", 2);
        assert_eq!(t.workers_room(), Some(1));
        t.list[1].pinned = true;
        assert_eq!(t.workers_room(), Some(2), "a pinned tab is not used");
        for c in 3..6 {
            assert!(t.add_cell(2, c, area()));
        }
        assert_eq!(t.workers_room(), None, "full");
        assert_eq!(t.next_workers_name(), "workers 3");
        t.list.remove(2);
        assert_eq!(
            t.next_workers_name(),
            "workers 2",
            "a freed number is reused"
        );
        assert_eq!(t.next_tab_name(), "tab 1");
    }

    #[test]
    fn a_tab_moves_in_the_bar_and_the_tab_on_screen_stays_the_same_one() {
        let mut t = Tabs::new("a", 0);
        t.insert_tab(1, "b", 1);
        t.insert_tab(2, "c", 2);
        t.active = 1;
        t.move_tab(2, 0);
        let names: Vec<&str> = t.list.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, ["c", "a", "b"]);
        assert_eq!(t.tab().name, "b", "b is still on screen");
        t.move_tab(0, 9);
        t.move_tab(1, 1);
        assert_eq!(
            t.list[0].name, "c",
            "out of range or the same place: nothing"
        );
    }

    #[test]
    fn a_workers_name_two_tabs_share_is_given_to_the_first_only() {
        let mut t = Tabs::new("main", 0);
        t.insert_tab(1, "workers 1", 1);
        t.insert_tab(2, "workers 1", 2);
        t.insert_tab(3, "notes", 3);
        t.insert_tab(4, "notes", 4);
        t.insert_tab(5, "workers 2", 5);
        assert!(t.rename_duplicate_workers());
        let names: Vec<&str> = t.list.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "main",
                "workers 1",
                "workers 3",
                "notes",
                "notes",
                "workers 2"
            ]
        );
        assert!(!t.rename_duplicate_workers());
    }
}
