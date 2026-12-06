//! Where cells go. A project has tabs (`Tabs`), each of one to four cells. The person moves things
//! by hand. An agent only states what it wants shown ("this document beside me", "that worker
//! beside me", "that worker away"), and the rules here decide everything else: which tab, which
//! cell, which occupant makes room, when a workers tab is made or goes. Two rules hold for every
//! placement request: the focused cell is never moved, closed or replaced, and a pinned tab
//! is never touched. Assigning a new main explicitly gives it a lone first tab.
use super::layout::Tree;
use super::ops::is_terminal_name;
use super::tabs::{Tabs, workers_number};
use super::{Agent, App, Id};
use ratatui::layout::Rect;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::time::Instant;

/// A new agent waits this long before the app places it itself: the app that made it gives it a
/// cell at once, and the shared layout (which other apps read) has it by then.
const APPEAR_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// An agent placed before that is in no cell, and whose cell the person did not close, is placed
/// again after this long (plus a jitter per app): the shared layout may be about to bring it.
const LOST_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// A session that stopped frees its cell after this long: a restart passes through stopped and
/// keeps its place.
const STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// A tab the app names (`main`, `workers N`, `tab N`); a tab with another name is the person's,
/// and the app moves nothing out of it.
fn auto_tab(name: &str) -> bool {
    name == "main" || workers_number(name).is_some() || name.starts_with("tab ")
}

/// What an agent is for in the layout.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Role {
    /// `*-main`: the first tab.
    Main,
    /// A terminal the app started (`<project>-bash<n>`): the person's own, in the main tab.
    Terminal,
    /// Everything else: starts in a workers tab, and may be moved by the main.
    Worker,
}
impl Role {
    pub fn of(a: &Agent) -> Role {
        if a.main.unwrap_or_else(|| a.name.ends_with("-main")) {
            Role::Main
        } else if is_terminal_name(&a.project, &a.name) {
            Role::Terminal
        } else {
            Role::Worker
        }
    }
}
/// A shell the program of which quit (the person typed `exit`): it goes with its cell, as when the
/// person closes it, and no shell takes its place. A terminal the person asked for
/// (`<project>-bash<n>`) or one an older pctl left where a run ended (`<project>-bash-<run>`).
pub fn closes_on_exit(a: &Agent) -> bool {
    let left_by_a_run = a
        .name
        .strip_prefix(&a.project)
        .and_then(|r| r.strip_prefix("-bash-"))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric()));
    a.status == "exited" && (Role::of(a) == Role::Terminal || left_by_a_run)
}
/// The name for the terminal a project's person asks for next, not in `taken`.
pub fn terminal_name(project: &str, taken: &dyn Fn(&str) -> bool) -> String {
    (1..)
        .map(|n| format!("{project}-bash{n}"))
        .find(|c| !taken(c))
        .unwrap_or_default()
}

/// What an agent asked for next to itself.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Way {
    /// Bring the worker next to me.
    Beside,
    /// Send the worker back to a workers tab.
    Away,
}

impl App {
    // ---- the tree of the tab on screen ----

    /// The cells of the tab on screen (a lone empty cell when no project is shown).
    pub(super) fn tree(&self) -> &Tree<u32> {
        match self.project.as_ref().and_then(|p| self.tabs.get(p)) {
            Some(t) => &t.tab().tree,
            None => &self.blank,
        }
    }
    pub(super) fn tree_mut(&mut self) -> &mut Tree<u32> {
        match self.project.as_ref().and_then(|p| self.tabs.get_mut(p)) {
            Some(t) => &mut t.tab_mut().tree,
            None => &mut self.blank,
        }
    }
    pub(super) fn tabs(&self) -> Option<&Tabs> {
        self.tabs.get(self.project.as_ref()?)
    }
    /// The area new cells are laid out in; a plausible one before the first draw.
    fn split_area(&self) -> Rect {
        if self.term.width > 0 {
            self.term
        } else {
            Rect::new(0, 0, 100, 40)
        }
    }
    /// The project has its tabs: one tab with an empty cell until its agents are known.
    pub(super) fn ensure_tabs(&mut self, p: &Id) {
        if !self.tabs.contains_key(p) {
            let cell = self.new_pane(None);
            self.tabs.insert(p.clone(), Tabs::new("main", cell));
        }
    }
    pub(super) fn stamp(&mut self, cell: u32) {
        self.stamps += 1;
        if let Some(p) = self.panes.get_mut(&cell) {
            p.placed = self.stamps;
            p.auto_placed = false;
        }
    }
    pub(super) fn manual_tab(&mut self, tab: usize) {
        let cells = self
            .project
            .as_ref()
            .and_then(|p| self.tabs.get(p))
            .and_then(|t| t.list.get(tab))
            .map(|t| t.tree.leaves().into_iter().copied().collect::<Vec<_>>())
            .unwrap_or_default();
        for cell in cells {
            if let Some(pane) = self.panes.get_mut(&cell) {
                pane.auto_placed = false;
            }
        }
    }

    // ---- finding cells ----

    /// The project and tab that hold a cell.
    pub(super) fn cell_home(&self, cell: u32) -> Option<(Id, usize)> {
        self.tabs
            .iter()
            .find_map(|(p, t)| Some((p.clone(), t.locate(cell)?.0)))
    }
    /// Where the agent is shown in this project's tabs: the tab and the cell.
    pub(super) fn cell_in(&self, p: &Id, agent: &Id) -> Option<(usize, u32)> {
        let tabs = self.tabs.get(p)?;
        tabs.list.iter().enumerate().find_map(|(i, tab)| {
            let cell = tab.tree.leaves().into_iter().copied().find(|c| {
                self.panes
                    .get(c)
                    .is_some_and(|x| x.agent.as_ref() == Some(agent))
            })?;
            Some((i, cell))
        })
    }
    /// Where an agent is shown, if anywhere: the project, tab and cell. Its own project's tabs
    /// first (a cell of another project's tab may show it too, by the person's choice).
    pub(super) fn cell_of(&self, agent: &Id) -> Option<(Id, usize, u32)> {
        let home = self
            .agents
            .iter()
            .find(|a| a.id() == *agent)
            .map(Agent::project_id);
        let mut projects: Vec<&Id> = self.tabs.keys().collect();
        projects.sort_by_key(|p| Some(*p) != home.as_ref());
        projects
            .into_iter()
            .find_map(|p| Some((p.clone(), self.cell_in(p, agent)?)))
            .map(|(p, (t, c))| (p, t, c))
    }
    pub(super) fn empty_cell(&self, cell: u32) -> bool {
        self.panes
            .get(&cell)
            .is_some_and(|p| p.agent.is_none() && p.doc.is_none() && p.card.is_none())
    }
    fn role_in(&self, cell: u32) -> Option<Role> {
        let id = self.panes.get(&cell)?.agent.as_ref()?;
        self.agents.iter().find(|a| a.id() == *id).map(Role::of)
    }
    /// The cell a person's keyboard is in, on this device or on another one that shows the project
    /// (it answers the owner's list): no agent may move, close or replace it.
    fn protected(&self, p: &Id, cell: u32) -> bool {
        (self.project.as_ref() == Some(p) && self.focused() == cell)
            || self.in_use_elsewhere(p, cell)
    }
    /// A person on another device is in this cell.
    fn in_use_elsewhere(&self, p: &Id, cell: u32) -> bool {
        self.panes.get(&cell).is_some_and(|x| {
            self.foci.get(&p.machine).is_some_and(|f| {
                f.iter()
                    .any(|(_, project, cid)| *project == p.name && *cid == x.cid)
            })
        })
    }

    // ---- the person's moves ----

    /// Go to a cell wherever it is: its project, its tab, and the keyboard in it.
    pub(super) fn goto_cell(&mut self, cell: u32) {
        if let Some((p, t)) = self.cell_home(cell) {
            if self.projects.hidden(&p) {
                return;
            }
            self.set_project(Some(p));
            self.activate_tab(t);
            self.focus_pane(cell);
        }
    }
    /// Show tab `t` of the project on screen. The cells keep their own focus.
    pub(super) fn activate_tab(&mut self, t: usize) {
        let Some(tabs) = self.project.as_ref().and_then(|p| self.tabs.get_mut(p)) else {
            return;
        };
        if t >= tabs.list.len() || t == tabs.active {
            return;
        }
        tabs.active = t;
        self.dragging = None;
        self.ask_sizes();
        self.laid_out();
        let cell = self.focused();
        self.note_read(cell);
    }
    /// The cells on screen ask their windows for their size again: another viewer may have
    /// changed a window while its cell was not shown.
    pub(super) fn ask_sizes(&mut self) {
        for id in self.visible() {
            self.view(id).asked = (0, 0);
        }
    }
    pub(super) fn step_tab(&mut self, forward: bool) {
        let Some(tabs) = self.tabs() else {
            return;
        };
        let n = tabs.list.len();
        let t = if forward {
            (tabs.active + 1) % n
        } else {
            (tabs.active + n - 1) % n
        };
        self.activate_tab(t);
    }
    pub(super) fn toggle_pin(&mut self, t: usize) {
        let Some(tab) = self
            .project
            .as_ref()
            .and_then(|p| self.tabs.get_mut(p))
            .and_then(|tabs| tabs.list.get_mut(t))
        else {
            return;
        };
        tab.pinned = !tab.pinned;
        let text = format!(
            "{} is {}",
            tab.name,
            if tab.pinned {
                "pinned: agents leave it alone"
            } else {
                "not pinned"
            }
        );
        self.say(text);
    }
    /// Take tab `t` off the bar. The agents in it keep running and stay in the sidebar.
    pub(super) fn close_tab(&mut self, t: usize) {
        let Some(tabs) = self.project.as_ref().and_then(|p| self.tabs.get_mut(p)) else {
            return;
        };
        if tabs.list.len() < 2 {
            return self.say("The last tab cannot be closed");
        }
        if t >= tabs.list.len() {
            return;
        }
        let gone: Vec<u32> = tabs.list[t].tree.leaves().into_iter().copied().collect();
        tabs.remove_tab(t);
        self.note_closed(&gone);
        for cell in gone {
            self.drop_cell(cell);
        }
        self.laid_out();
        let cell = self.focused();
        self.note_read(cell);
    }
    /// The names of the agents that have a cell in the project.
    pub(super) fn names_in_cells(&self, p: &Id) -> HashSet<String> {
        let Some(tabs) = self.tabs.get(p) else {
            return HashSet::new();
        };
        tabs.cells()
            .iter()
            .filter_map(|c| Some(self.panes.get(c)?.agent.as_ref()?.name.clone()))
            .collect()
    }
    /// An agent that had a cell at the last look and has none now, with no document in between
    /// (`adopt_layout` looks again), was taken out by the person (closed, or replaced by another
    /// agent): it is not put back.
    pub(super) fn note_removed(&mut self, p: &Id) {
        let now = self.names_in_cells(p);
        let before = self.had_cells.insert(p.clone(), now.clone());
        let listed: HashSet<&str> = self
            .project_agents(p)
            .iter()
            .map(|a| a.name.as_str())
            .collect();
        // A name no longer in `placed` was let go by the app itself (a closed or stopped session).
        let placed = self
            .tabs
            .get(p)
            .map(|t| t.placed.clone())
            .unwrap_or_default();
        let out: Vec<String> = before
            .into_iter()
            .flatten()
            .filter(|n| !now.contains(n) && listed.contains(n.as_str()) && placed.contains(n))
            .collect();
        if let Some(t) = self.tabs.get_mut(p) {
            t.closed.extend(out);
        }
    }
    /// The person closed these cells: their agents are not put back.
    pub(super) fn note_closed(&mut self, cells: &[u32]) {
        // A session that is not running and has no cell now leaves the list (not the main).
        let gone: Vec<Id> = cells
            .iter()
            .filter_map(|c| self.panes.get(c)?.agent.clone())
            .filter(|id| {
                self.agents
                    .iter()
                    .any(|a| a.id() == *id && a.ended() && !a.viewer && Role::of(a) != Role::Main)
            })
            .collect();
        self.removing.extend(gone);
        let names: Vec<String> = cells
            .iter()
            .filter_map(|c| Some(self.panes.get(c)?.agent.as_ref()?.name.clone()))
            .collect();
        if let Some(t) = self.project.as_ref().and_then(|p| self.tabs.get_mut(p)) {
            t.closed.extend(names);
        }
    }
    /// A cell that is gone from every tab: its document place is kept, its reader ended.
    pub(super) fn drop_cell(&mut self, cell: u32) {
        self.retire_media_input(cell);
        self.stash_doc_pane(cell);
        let gone = self.panes.remove(&cell).and_then(|p| p.agent);
        self.release(gone);
    }
    /// Workers tabs left with nothing but empty cells go (not the tab on screen, a pinned one, or
    /// one with a cell a person is in): a repaired layout can leave such tabs behind.
    pub(super) fn drop_empty_workers(&mut self, p: &Id) {
        let Some(tabs) = self.tabs.get(p) else {
            return;
        };
        let gone: Vec<usize> = (0..tabs.list.len())
            .filter(|i| {
                let t = &tabs.list[*i];
                *i != tabs.active
                    && !t.pinned
                    && workers_number(&t.name).is_some()
                    && t.tree
                        .leaves()
                        .iter()
                        .all(|c| self.empty_cell(**c) && !self.protected(p, **c))
            })
            .collect();
        if gone.is_empty() {
            return;
        }
        for i in gone.into_iter().rev() {
            let Some(tabs) = self.tabs.get_mut(p) else {
                return;
            };
            let cells: Vec<u32> = tabs.list[i].tree.leaves().into_iter().copied().collect();
            tabs.remove_tab(i);
            for c in cells {
                self.drop_cell(c);
            }
        }
        if self.project.as_ref() == Some(p) {
            self.laid_out();
        }
    }
    /// An empty cell for something the person asked to see: the focused cell when it is empty,
    /// else a new cell beside it when the tab has room, else a new tab (the status line says so).
    pub(super) fn cell_for_person(&mut self, p: &Id) -> u32 {
        self.ensure_tabs(p);
        let area = self.split_area();
        let shown = self.project.as_ref() == Some(p);
        let focused = shown.then(|| self.focused());
        if let Some(f) = focused.filter(|f| self.empty_cell(*f)) {
            return f;
        }
        let cell = self.new_pane(None);
        let Some(tabs) = self.tabs.get_mut(p) else {
            return cell;
        };
        let active = tabs.active;
        let added = match focused {
            Some(f) => tabs.add_beside(active, f, cell, area),
            None => tabs.add_cell(active, cell, area),
        };
        let mut full = None;
        if !added {
            let name = tabs.next_tab_name();
            let at = tabs.list.len();
            tabs.insert_tab(at, &name, cell);
            full = Some(name);
        }
        self.stamp(cell);
        if let Some(name) = full {
            self.say(format!("The tab holds four cells: opened {name}"));
        } else if shown {
            self.laid_out();
        }
        cell
    }

    // ---- what agents get, by role ----

    /// The agents of a project that no cell has been given yet get their place by role: a main
    /// the first tab, a terminal the main's tab, a worker a workers tab (four to a tab).
    pub(super) fn place_new(&mut self, p: &Id) {
        self.ensure_tabs(p);
        let mut new: Vec<Agent> = self
            .project_agents(p)
            .into_iter()
            .filter(|a| !self.tabs[p].placed.contains(&a.name))
            // A stopped session gets no cell (but the main, which keeps one with Start); it is
            // placed when it runs.
            .filter(|a| !a.ended() || Role::of(a) == Role::Main)
            .filter(|a| {
                self.appeared
                    .get(&a.id())
                    .is_none_or(|t| t.elapsed() >= APPEAR_WAIT)
            })
            .cloned()
            .collect();
        // An agent that has a name in `placed` but no cell, and that the person did not close, lost
        // its cell some other way (two apps repaired a document differently): it is placed again.
        let jitter = self.app_id.bytes().map(u64::from).sum::<u64>() % 2000;
        let wait = LOST_WAIT + std::time::Duration::from_millis(jitter);
        let lost: Vec<Agent> = self
            .project_agents(p)
            .into_iter()
            .filter(|a| {
                let t = &self.tabs[p];
                t.placed.contains(&a.name)
                    && !t.closed.contains(&a.name)
                    && (!a.ended() || Role::of(a) == Role::Main)
            })
            .filter(|a| self.cell_in(p, &a.id()).is_none())
            .cloned()
            .collect();
        self.lost_seen
            .retain(|(q, id), _| q != p || lost.iter().any(|a| a.id() == *id));
        for a in lost {
            let since = *self
                .lost_seen
                .entry((p.clone(), a.id()))
                .or_insert_with(Instant::now);
            if since.elapsed() >= wait && !new.iter().any(|n| n.id() == a.id()) {
                self.lost_seen.remove(&(p.clone(), a.id()));
                new.push(a);
            }
        }
        new.sort_by_key(|a| match Role::of(a) {
            Role::Main => 0,
            Role::Terminal => 1,
            Role::Worker => 2,
        });
        for a in &new {
            self.tabs
                .get_mut(p)
                .map(|t| t.placed.insert(a.name.clone()));
            self.auto_place(p, a);
        }
    }
    /// Every caller assigns the same role. Moving its cell preserves the keyboard's cell.
    pub(super) fn arrange_main(&mut self, p: &Id) {
        if self.arranges(&p.machine) {
            return;
        }
        let Some(main) = self.agents.iter().find(|a| {
            a.machine == p.machine && a.project == p.name && !a.viewer && a.main == Some(true)
        }) else {
            return;
        };
        let key = main.main_target.as_ref().map_or(&main.name, |t| &t.1);
        if self
            .tabs
            .get(p)
            .is_none_or(|t| t.main.as_ref() == Some(key))
        {
            return;
        }
        let key = key.clone();
        let main = main.clone();
        let before = self.tabs[p].list.clone();
        if self.cell_in(p, &main.id()).is_none() {
            let blank = self.blank_cell(p);
            let known: HashSet<String> = self.tabs[p].list.iter().map(|t| t.id.clone()).collect();
            if let Some(tabs) = self.tabs.get_mut(p) {
                tabs.closed.remove(&main.name);
                tabs.placed.insert(main.name.clone());
            }
            self.auto_place(p, &main);
            if let Some((_, cell)) = self.cell_in(p, &main.id()) {
                if blank.is_none()
                    && let Some(pane) = self.panes.get_mut(&cell)
                {
                    pane.cid = format!("{key}-main-cell");
                }
                if let Some(tabs) = self.tabs.get_mut(p) {
                    for tab in &mut tabs.list {
                        if !known.contains(&tab.id) {
                            tab.id = format!("{key}-main-tab");
                        }
                    }
                }
            }
        }
        let Some((_, cell)) = self.cell_in(p, &main.id()) else {
            return;
        };
        if let Some(tabs) = self.tabs.get_mut(p) {
            tabs.promote_main(cell, &key);
        }
        self.save_soon();
        if self.tabs[p].list != before {
            self.stamp(cell);
            if self.project.as_ref() == Some(p) {
                self.say(format!("{} is now main: moved to the main tab", main.name));
                self.laid_out();
            }
        }
    }
    /// The only cell of a project with no agent in it yet: whatever comes first takes it.
    fn blank_cell(&self, p: &Id) -> Option<u32> {
        let t = self.tabs.get(p)?;
        let [tab] = &t.list[..] else {
            return None;
        };
        let [cell] = tab.tree.leaves()[..] else {
            return None;
        };
        self.empty_cell(*cell).then_some(*cell)
    }
    fn auto_place(&mut self, p: &Id, a: &Agent) {
        let id = a.id();
        if self.cell_in(p, &id).is_some() {
            return;
        }
        let role = Role::of(a);
        if let Some(cell) = self.blank_cell(p) {
            if let Some(pane) = self.panes.get_mut(&cell) {
                pane.agent = Some(id);
                pane.view.next = None;
            }
            if let Some(tabs) = self.tabs.get_mut(p) {
                let name = match role {
                    Role::Worker if workers_number(&tabs.tab().name).is_some() => None,
                    Role::Worker => Some(tabs.next_workers_name()),
                    _ => Some("main".into()),
                };
                if let Some(name) = name {
                    tabs.tab_mut().name = name;
                }
            }
            self.stamp(cell);
            self.panes.get_mut(&cell).unwrap().auto_placed = true;
            return;
        }
        let area = self.split_area();
        let cell = self.new_pane(Some(id));
        self.stamp(cell);
        self.panes.get_mut(&cell).unwrap().auto_placed = true;
        let Some(tabs) = self.tabs.get_mut(p) else {
            return;
        };
        let room = |t: &super::tabs::Tab| {
            !t.pinned && workers_number(&t.name).is_none() && t.tree.len() < 4
        };
        let at = tabs.list.len();
        let t = match role {
            Role::Main
                if tabs
                    .list
                    .first()
                    .is_some_and(|t| t.name == "main" && room(t)) =>
            {
                tabs.add_cell(0, cell, area);
                0
            }
            Role::Main => tabs.insert_tab(0, "main", cell),
            Role::Terminal => match tabs.list.iter().position(room) {
                Some(t) => {
                    tabs.add_cell(t, cell, area);
                    t
                }
                None => {
                    let name = tabs.next_tab_name();
                    tabs.insert_tab(at, &name, cell)
                }
            },
            Role::Worker => match tabs.workers_room() {
                Some(t) => {
                    tabs.add_cell(t, cell, area);
                    t
                }
                None => {
                    let name = tabs.next_workers_name();
                    tabs.insert_tab(at, &name, cell)
                }
            },
        };
        if self.project.as_ref() == Some(p) && self.tabs[p].active == t {
            self.laid_out();
        }
    }
    /// Documents that were listed in `before` and have just been retired (an agent's
    /// `pctl show --done`) lose their cells, on this device as on every other one that sees it.
    /// Not once: a cell the person is using or in a pinned tab stays, and only the row goes.
    pub(super) fn close_retired(&mut self, before: &[super::DocRow]) {
        let retired: Vec<Id> = before
            .iter()
            .map(|b| Id::new(&b.machine, &b.id))
            .filter(|d| {
                !self
                    .docs
                    .iter()
                    .any(|x| x.machine == d.machine && x.id == d.name)
                    && self
                        .done_docs
                        .iter()
                        .any(|x| x.machine == d.machine && x.id == d.name)
            })
            .collect();
        let mut changed = false;
        for doc in retired {
            let cells: Vec<u32> = self
                .tabs
                .values()
                .flat_map(|t| t.cells())
                .filter(|c| {
                    self.panes.get(c).is_some_and(|p| {
                        p.doc.as_ref().is_some_and(|d| d.doc == doc)
                            || p.card.as_ref() == Some(&doc)
                    })
                })
                .collect();
            for cell in cells {
                let Some((p, t)) = self.cell_home(cell) else {
                    continue;
                };
                if self.tabs[&p].list[t].pinned || self.protected(&p, cell) {
                    continue;
                }
                if self.tabs.get_mut(&p).is_some_and(|x| x.remove_cell(cell)) {
                    self.drop_cell(cell);
                    changed |= self.project.as_ref() == Some(&p);
                }
            }
        }
        if changed {
            self.laid_out();
        }
    }
    /// A closed worker frees its slot: cells whose agent is gone from its computer's list leave
    /// their tab (an empty tab goes with them), also the focused one, which shows nothing now.
    /// A pinned tab stays as it is.
    pub(super) fn prune(&mut self, machine: &str) {
        let gone: Vec<(Id, u32)> = self
            .tabs
            .iter()
            .flat_map(|(p, t)| {
                t.list
                    .iter()
                    .filter(|tab| !tab.pinned)
                    .flat_map(|tab| tab.tree.leaves().into_iter().copied())
                    .map(|c| (p.clone(), c))
            })
            .filter(|(_, c)| {
                self.panes
                    .get(c)
                    .and_then(|x| x.agent.as_ref())
                    .is_some_and(|a| {
                        a.machine == machine && !self.agents.iter().any(|x| x.id() == *a)
                    })
            })
            .collect();
        let mut changed = false;
        for (p, cell) in gone {
            let name = self.panes.get(&cell).and_then(|x| x.agent.clone());
            let removed = self.tabs.get_mut(&p).is_some_and(|t| t.remove_cell(cell));
            if removed {
                self.drop_cell(cell);
                changed |= self.project.as_ref() == Some(&p);
            }
            if let (Some(n), Some(t)) = (name, self.tabs.get_mut(&p)) {
                t.placed.remove(&n.name);
                t.closed.remove(&n.name);
            }
        }
        // Names of sessions that are gone from every list leave the record of who was placed or
        // closed, so the shared layout does not keep them.
        let named: HashSet<&str> = self.agents.iter().map(|a| a.name.as_str()).collect();
        for t in self.tabs.values_mut() {
            t.placed.retain(|n| named.contains(n.as_str()));
            t.closed.retain(|n| named.contains(n.as_str()));
            t.ids.retain(|n, _| named.contains(n.as_str()));
        }
        if changed {
            self.laid_out();
        }
    }

    /// `placed` and `closed` name sessions; a name can be used again by a new session (closed, then
    /// added again). Each name is kept with the registration id it had, and a listed session whose
    /// id differs is another one: its name leaves both sets, so it is placed as new.
    pub(super) fn forget_reused_names(&mut self, machine: &str) {
        let listed: HashMap<(String, String), String> = self
            .agents
            .iter()
            .filter(|a| a.machine == machine && !a.agent_id.is_empty())
            .map(|a| ((a.project.clone(), a.name.clone()), a.agent_id.clone()))
            .collect();
        for (p, tabs) in self.tabs.iter_mut().filter(|(p, _)| p.machine == machine) {
            let names: Vec<String> = tabs.placed.union(&tabs.closed).cloned().collect();
            for name in names {
                let Some(now) = listed.get(&(p.name.clone(), name.clone())) else {
                    continue;
                };
                match tabs.ids.get(&name) {
                    Some(was) if was != now => {
                        tabs.placed.remove(&name);
                        tabs.closed.remove(&name);
                        tabs.ids.remove(&name);
                    }
                    Some(_) => {}
                    None => {
                        tabs.ids.insert(name, now.clone());
                    }
                }
            }
        }
    }
    /// A session that stopped (not the main) frees its cell after `STOP_WAIT`, as a closed one
    /// does, and is placed by role again when it runs. Its cell stays while a person is in it, in
    /// a pinned tab, and in a tab the person named.
    pub(super) fn release_stopped(&mut self, machine: &str) {
        let now = Instant::now();
        let stopped: HashSet<Id> = self
            .agents
            .iter()
            .filter(|a| a.machine == machine && a.ended())
            .filter(|a| Role::of(a) != Role::Main)
            .map(Agent::id)
            .collect();
        self.stopped_since
            .retain(|id, _| id.machine != machine || stopped.contains(id));
        for id in &stopped {
            self.stopped_since.entry(id.clone()).or_insert(now);
        }
        let due: Vec<(Id, Id)> = self
            .agents
            .iter()
            .filter(|a| {
                self.stopped_since
                    .get(&a.id())
                    .is_some_and(|t| t.elapsed() >= STOP_WAIT)
            })
            .map(|a| (a.project_id(), a.id()))
            .collect();
        let mut changed = false;
        for (p, id) in due {
            let Some((t, cell)) = self.cell_in(&p, &id) else {
                continue;
            };
            let tab = &self.tabs[&p].list[t];
            if tab.pinned || !auto_tab(&tab.name) || self.protected(&p, cell) {
                continue;
            }
            if let Some(tabs) = self.tabs.get_mut(&p)
                && tabs.remove_cell(cell)
            {
                tabs.placed.remove(&id.name);
                self.drop_cell(cell);
                changed |= self.project.as_ref() == Some(&p);
            }
        }
        if changed {
            self.laid_out();
        }
    }

    // ---- what agents ask for ----

    /// An empty cell next to the agent `me` for something it wants shown: in its tab when there
    /// is room, else after the least recently placed worker beside it moved to a workers tab,
    /// else (a pinned tab, nothing to move) a tab of its own, named `tab_name`. No focus moves.
    pub(super) fn cell_beside(&mut self, me: &Id, tab_name: &str) -> Option<u32> {
        let (p, t, mine) = self.cell_of(me)?;
        let area = self.split_area();
        let pinned = self.tabs.get(&p)?.list[t].pinned;
        let full = self.tabs.get(&p)?.list[t].tree.len() >= 4;
        let room = !pinned && (!full || self.make_room(&p, t, mine));
        let cell = self.new_pane(None);
        self.stamp(cell);
        let tabs = self.tabs.get_mut(&p)?;
        if room && tabs.add_doc_beside(t, mine, cell, area) {
            if self.project.as_ref() == Some(&p) && self.tabs[&p].active == t {
                self.laid_out();
            }
        } else {
            let at = tabs.list.len();
            tabs.insert_tab(at, tab_name, cell);
        }
        Some(cell)
    }
    /// A new tab for something an agent wants shown (`show --open tab`): at the end, not focused.
    pub(super) fn cell_in_new_tab(&mut self, p: &Id, name: &str) -> u32 {
        self.ensure_tabs(p);
        let cell = self.new_pane(None);
        self.stamp(cell);
        if let Some(tabs) = self.tabs.get_mut(p) {
            let at = tabs.list.len();
            tabs.insert_tab(at, name, cell);
        }
        cell
    }
    /// Free a place in tab `t` by moving a worker out of it: the least recently placed one that
    /// is not `keep` and not the focused cell. Whether a place is free now.
    fn make_room(&mut self, p: &Id, t: usize, keep: u32) -> bool {
        let Some(tab) = self.tabs.get(p).and_then(|x| x.list.get(t)) else {
            return false;
        };
        if tab.pinned {
            return false;
        }
        let pick = tab
            .tree
            .leaves()
            .into_iter()
            .copied()
            .filter(|c| *c != keep && !self.protected(p, *c))
            .filter(|c| self.role_in(*c) == Some(Role::Worker))
            .min_by_key(|c| self.panes.get(c).map_or(0, |x| x.placed));
        pick.is_some_and(|c| self.send_away(p, c))
    }
    /// Move the cell to a workers tab (one with room, else a new one). False when it may not
    /// move: it is in a pinned tab, already in a workers tab, or the only cell there is.
    fn send_away(&mut self, p: &Id, cell: u32) -> bool {
        let area = self.split_area();
        let Some(tabs) = self.tabs.get_mut(p) else {
            return false;
        };
        let Some((t, _)) = tabs.locate(cell) else {
            return false;
        };
        if tabs.list[t].pinned || workers_number(&tabs.list[t].name).is_some() {
            return false;
        }
        let was_active = self.project.as_ref() == Some(p) && tabs.active == t;
        if !tabs.remove_cell(cell) {
            return false;
        }
        match tabs.workers_room() {
            Some(w) => {
                tabs.add_cell(w, cell, area);
            }
            None => {
                let name = tabs.next_workers_name();
                let at = tabs.list.len();
                tabs.insert_tab(at, &name, cell);
            }
        }
        self.stamp(cell);
        if was_active {
            self.laid_out();
        }
        true
    }
    /// An agent asked for another agent of its project (`pctl place`). Why not, when it could not.
    pub(super) fn place_worker(&mut self, me: &Id, who: &Id, way: Way) -> Result<String, String> {
        let out = self.place_worker_inner(me, who, way);
        if out.is_ok() {
            for id in [Some(who), (way == Way::Beside).then_some(me)]
                .into_iter()
                .flatten()
            {
                if let Some((_, _, cell)) = self.cell_of(id) {
                    self.panes.get_mut(&cell).unwrap().auto_placed = false;
                }
            }
        }
        out
    }
    fn place_worker_inner(&mut self, me: &Id, who: &Id, way: Way) -> Result<String, String> {
        let find = |id: &Id| self.agents.iter().find(|a| a.id() == *id).cloned();
        let (Some(a), Some(w)) = (find(me), find(who)) else {
            return Err("no such session".into());
        };
        if a.project_id() != w.project_id() {
            return Err(format!("{} is in another project", who.name));
        }
        let p = a.project_id();
        let Some((_, t, mine)) = self.cell_of(me) else {
            return Err(format!("{} is not on screen", me.name));
        };
        let at = self.cell_of(who).filter(|(q, ..)| *q == p);
        if let Some((_, wt, wc)) = &at {
            let tabs = &self.tabs[&p];
            if tabs.list[*wt].pinned {
                return Err(format!("{} is in a pinned tab", tabs.list[*wt].name));
            }
            if self.protected(&p, *wc) {
                return Err(format!("{} is the cell being used", who.name));
            }
        }
        match way {
            Way::Away => {
                let Some((_, _, wc)) = at else {
                    return Ok(format!("{} is not on screen", who.name));
                };
                if self.send_away(&p, wc) {
                    let tab = self
                        .cell_home(wc)
                        .map(|(_, t)| self.tabs[&p].list[t].name.clone());
                    Ok(format!("moved {} to {}", who.name, tab.unwrap_or_default()))
                } else {
                    Ok(format!("{} is already in a workers tab", who.name))
                }
            }
            Way::Beside => {
                if self.tabs[&p].list[t].pinned {
                    return Err(format!("{} is pinned", self.tabs[&p].list[t].name));
                }
                if at.as_ref().is_some_and(|(_, wt, _)| *wt == t) {
                    return Ok(format!("{} is already beside {}", who.name, me.name));
                }
                if self.tabs[&p].list[t].tree.len() >= 4 && !self.make_room(&p, t, mine) {
                    return Err("no room in the tab".into());
                }
                let area = self.split_area();
                let cell = match at {
                    Some((_, _, wc)) => {
                        // Leave the old tab; the cell itself moves.
                        if !self.tabs.get_mut(&p).is_some_and(|x| x.remove_cell(wc)) {
                            return Err(format!("{} cannot leave its tab", who.name));
                        }
                        wc
                    }
                    None => self.new_pane(Some(who.clone())),
                };
                self.stamp(cell);
                // Removing a lone cell may have dropped a tab before this one.
                let Some((_, t, _)) = self.cell_of(me) else {
                    return Err("lost the way".into());
                };
                self.tabs
                    .get_mut(&p)
                    .map(|x| x.placed.insert(who.name.clone()));
                if !self
                    .tabs
                    .get_mut(&p)
                    .is_some_and(|x| x.add_beside(t, mine, cell, area))
                {
                    return Err("no room in the tab".into());
                }
                self.laid_out();
                Ok(format!("placed {} beside {}", who.name, me.name))
            }
        }
    }

    // ---- what the file and the shared layout keep ----

    /// The shared document of a project: its tabs (names, pins, cells with what each holds, no
    /// keyboard focus) and the agents already placed. The same on every device.
    pub(super) fn layout_doc(&self, p: &Id) -> Option<Value> {
        let tabs = self.tabs.get(p)?;
        Some(self.to_shared(p, self.tabs_value(p, tabs, false)))
    }
    fn tabs_value(&self, p: &Id, tabs: &Tabs, with_focus: bool) -> Value {
        let list: Vec<Value> = tabs
            .list
            .iter()
            .map(|t| {
                let mut v = t.tree.to_json(&|id| self.agent_json(*id));
                if !with_focus && let Some(o) = v.as_object_mut() {
                    o.remove("focus");
                }
                v["id"] = json!(t.id);
                v["name"] = json!(t.name);
                v["pinned"] = json!(t.pinned);
                v
            })
            .collect();
        let mut placed: Vec<&String> = tabs.placed.iter().collect();
        placed.sort();
        let mut closed: Vec<&String> = tabs.closed.iter().collect();
        closed.sort();
        let opens: serde_json::Map<String, Value> = tabs
            .opens
            .iter()
            .map(|(k, v)| (k.clone(), json!(v)))
            .collect();
        // A name not recorded yet takes the listed session's id, so the first write that names it
        // carries it (an app may leave before `forget_reused_names` runs again).
        let ids: serde_json::Map<String, Value> = tabs
            .placed
            .union(&tabs.closed)
            .filter_map(|n| {
                let id = tabs.ids.get(n).cloned().or_else(|| {
                    self.agents
                        .iter()
                        .find(|a| a.machine == p.machine && a.project == p.name && &a.name == n)
                        .map(|a| a.agent_id.clone())
                        .filter(|i| !i.is_empty())
                })?;
                Some((n.clone(), json!(id)))
            })
            .collect();
        json!({"tabs": list, "placed": placed, "closed": closed, "agent_ids": ids, "applied_places": tabs.applied_places, "opens": opens, "main": tabs.main})
    }
    /// The tabs of every project as app-view.json keeps them: the shared document plus what is
    /// this device's (the tab on screen, the focus in each tab). A document cell is kept as a
    /// reference; its place in the document is in `reading`.
    pub(super) fn tabs_json(&self) -> Vec<Value> {
        let mut out = vec![];
        for (p, tabs) in self
            .tabs
            .iter()
            .filter(|(p, _)| p.name != crate::memory::PROJECT && self.mach(&p.machine).is_some())
        {
            let mut v = self.tabs_value(p, tabs, true);
            v["machine"] = json!(p.machine);
            v["project"] = json!(p.name);
            v["active"] = json!(tabs.active);
            v["active_tab"] = json!(tabs.tab().id);
            out.push(v);
        }
        out
    }
    /// An agent the document puts in two cells (two apps placed it at once): the cell this app
    /// already shows it in is the one that stays.
    fn keepers(&self, v: &Value, reuse: &HashMap<String, u32>) -> HashMap<Id, String> {
        fn leaves<'a>(n: &'a Value, out: &mut Vec<&'a Value>) {
            if n.get("split").is_some() {
                leaves(&n["a"], out);
                leaves(&n["b"], out);
            } else {
                out.push(n);
            }
        }
        let mut all = vec![];
        for t in v["tabs"].as_array().into_iter().flatten() {
            leaves(&t["tree"], &mut all);
        }
        let agent = |l: &Value| {
            Some(Id::new(
                l["machine"].as_str().unwrap_or_default(),
                l["agent"].as_str()?,
            ))
        };
        let mut count: HashMap<Id, usize> = HashMap::new();
        for a in all.iter().filter_map(|l| agent(l)) {
            *count.entry(a).or_default() += 1;
        }
        all.iter()
            .filter_map(|l| {
                let (a, cid) = (agent(l)?, l["cell"].as_str()?);
                let shown = reuse
                    .get(cid)
                    .and_then(|p| self.panes.get(p))
                    .is_some_and(|p| p.agent.as_ref() == Some(&a));
                (count.get(&a)? > &1 && shown).then(|| (a, cid.to_string()))
            })
            .collect()
    }
    /// The tabs of one project from the file or from the shared layout. An agent in two cells is
    /// kept in the first. Cells named in `reuse` (by their id) keep their pane: its screen, its
    /// reader. `settled`: whether the tabs are made (a file) or the person's own layout is.
    pub(super) fn tabs_from_json(
        &mut self,
        v: &Value,
        reuse: &HashMap<String, u32>,
    ) -> Option<Tabs> {
        let mut seen: HashSet<Id> = HashSet::new();
        let keep = self.keepers(v, reuse);
        let mut list = vec![];
        for t in v["tabs"].as_array()?.iter().take(32) {
            if let Some(tree) = self.tree_from_json(t, &mut seen, reuse, &keep) {
                let mut tab = super::tabs::Tab::new(
                    &t["name"]
                        .as_str()
                        .unwrap_or("tab")
                        .chars()
                        .take(40)
                        .collect::<String>(),
                    tree,
                );
                if let Some(id) = t["id"].as_str().filter(|i| !i.is_empty()) {
                    tab.id = id.to_string();
                }
                tab.pinned = t["pinned"] == true;
                list.push(tab);
            }
        }
        if list.is_empty() {
            return None;
        }
        let placed = v["placed"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|n| Some(n.as_str()?.to_string()))
            .collect();
        let closed = v["closed"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|n| Some(n.as_str()?.to_string()))
            .collect();
        let active = v["active_tab"]
            .as_str()
            .and_then(|id| list.iter().position(|t| t.id == id))
            .unwrap_or_else(|| (v["active"].as_u64().unwrap_or(0) as usize).min(list.len() - 1));
        let ids = v["agent_ids"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(n, i)| Some((n.clone(), i.as_str()?.to_string())))
            .collect();
        let mut tabs = Tabs {
            list,
            active,
            placed,
            closed,
            ids,
            applied_places: v["applied_places"].as_u64().unwrap_or(0),
            main: v["main"].as_str().map(String::from),
            opens: v["opens"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(k, n)| Some((k.clone(), n.as_u64()?)))
                .collect(),
            settled: true,
        };
        tabs.rename_duplicate_workers();
        Some(tabs)
    }
}
