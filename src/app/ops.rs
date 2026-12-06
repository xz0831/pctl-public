//! Layout operations: one change to a project's shared arrangement, applied to its document by
//! the computer that holds the project (design: handoff 2026-10-22, layout operations). An
//! operation names what it changes by ids that every viewer shares: a tab by its id, a cell by its
//! `cell` id, a session by its name (with the registration id it had in `agent_ids`). Applying is a
//! pure function of the document, the operation and what the owner knows (`Ctx`), so any process
//! that applies the same operations in the same order makes the same document; ids it has to
//! invent come from the operation's id.
//!
//! The rules are the ones the apps run today (`place.rs`), on the document instead of an app's
//! cells: where a new session goes by its role, which stopped one leaves its cell, how the main is
//! arranged, what a `pctl place` and a `show --open` do. The computer that holds the project
//! applies them (`Core::layout_apply`).
use super::layout::{Dir, Tree};
use super::tabs::{Carry, Drop, Tab, Tabs, workers_number};
use ratatui::layout::Rect;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};

/// The area new cells are laid out for: the owner has no screen, and every viewer must get the
/// same tree (each draws it at its own size).
const AREA: Rect = Rect {
    x: 0,
    y: 0,
    width: 160,
    height: 48,
};

/// What a session is for in the layout (as `place::Role`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Main,
    Terminal,
    Worker,
}

/// A session of the project as the owner lists it.
#[derive(Clone, Debug)]
pub struct Session {
    pub name: String,
    pub agent_id: String,
    pub role: Role,
    pub stopped: bool,
}

/// What the owner knows when it applies: the project's sessions and the cells (by `cell` id) a
/// person is in on some device, which no automatic operation moves, closes or replaces.
#[derive(Clone, Debug, Default)]
pub struct Ctx {
    pub sessions: Vec<Session>,
    pub in_use: HashSet<String>,
    pub viewed_tabs: HashSet<String>,
}
impl Ctx {
    fn session(&self, name: &str) -> Option<&Session> {
        self.sessions.iter().find(|s| s.name == name)
    }
    fn main(&self) -> Option<&Session> {
        self.sessions.iter().find(|s| s.role == Role::Main)
    }
}

/// One change. A person's come from an app; the automatic ones (`auto.*`) only from the owner.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", content = "args")]
pub enum Op {
    #[serde(rename = "tab.new")]
    TabNew {
        tab: String,
        name: String,
        #[serde(default)]
        after: Option<String>,
        cell: String,
        #[serde(default)]
        shows: Option<Value>,
    },
    #[serde(rename = "tab.close")]
    TabClose { tab: String },
    #[serde(rename = "tab.rename")]
    TabRename { tab: String, name: String },
    /// After `after`, or first when it is none.
    #[serde(rename = "tab.move")]
    TabMove {
        tab: String,
        #[serde(default)]
        after: Option<String>,
    },
    #[serde(rename = "tab.pin")]
    TabPin { tab: String, pinned: bool },
    #[serde(rename = "cell.split")]
    CellSplit {
        cell: String,
        down: bool,
        new: String,
        #[serde(default)]
        shows: Option<Value>,
    },
    #[serde(rename = "cell.close")]
    CellClose { cell: String },
    #[serde(rename = "cell.show")]
    CellShow { cell: String, shows: Value },
    #[serde(rename = "cell.beside")]
    CellBeside {
        cell: String,
        new: String,
        shows: Value,
    },
    #[serde(rename = "cell.move")]
    CellMove { cell: String, to_tab: String },
    /// The split at `path` (false: first half, true: second, from the root) of tab `tab`.
    #[serde(rename = "split.ratio")]
    SplitRatio {
        tab: String,
        path: Vec<bool>,
        ratio: u16,
    },
    #[serde(rename = "auto.place")]
    Place { agent: String },
    #[serde(rename = "auto.release")]
    Release { agent: String },
    #[serde(rename = "auto.prune")]
    Prune { agent: String },
    #[serde(rename = "auto.arrange_main")]
    ArrangeMain,
    #[serde(rename = "workers.tidy")]
    TidyWorkers,
    #[serde(rename = "auto.tidy_workers")]
    AutoTidyWorkers,
    /// The session `from` is called `to` now (same registration): its cells and marks follow.
    #[serde(rename = "auto.rename")]
    Rename { from: String, to: String },
    /// `pctl place`: `who` beside `by`, or away to a workers tab.
    #[serde(rename = "auto.place_request")]
    PlaceRequest { by: String, who: String, away: bool },
    /// `pctl show --open`: the document (`shows`) beside `by`, or in a tab of its own.
    #[serde(rename = "auto.open_doc")]
    OpenDoc {
        by: String,
        shows: Value,
        tab: bool,
        name: String,
    },
    /// A document open in a cell takes the form its kind asks now (a reader became a card when its
    /// record turned out to be a page, or the other way).
    #[serde(rename = "auto.reform_doc")]
    ReformDoc { shows: Value, name: String },
    #[serde(rename = "auto.drop_empty_workers")]
    DropEmptyWorkers,
    /// The agents' document cell (`Doc::agent_doc`), once the person read it and left it.
    #[serde(rename = "auto.close_doc")]
    CloseDoc { cell: String, name: String },
    /// A tab's cells as a whole (`tree`, as the shared document has it), or, when the owner has no
    /// such tab, a new one `name` after `after` (first when none): what an app sends for cells it changed (by hand, or by its own placing until the
    /// owner places sessions itself). A tab's name and pin go by their own operations.
    #[serde(rename = "tab.set")]
    TabSet {
        tab: String,
        tree: Value,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        after: Option<String>,
    },
    /// Changes to the record of placed and closed sessions and their ids, and the main the tabs
    /// were arranged for.
    #[serde(rename = "marks")]
    Marks {
        #[serde(default)]
        placed: Vec<String>,
        #[serde(default)]
        unplaced: Vec<String>,
        #[serde(default)]
        closed: Vec<String>,
        #[serde(default)]
        unclosed: Vec<String>,
        #[serde(default)]
        ids: Map<String, Value>,
        #[serde(default)]
        main: Option<String>,
        /// The last `pctl place` request and, by document, `--open` ask acted on: the higher wins
        /// (until the owner acts on them itself, the first app to act records them).
        #[serde(default)]
        applied_places: Option<u64>,
        #[serde(default)]
        opens: Map<String, Value>,
    },
}

/// What became of an operation, with words for the person's status line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Applied(String),
    /// Nothing to change (already so, or nothing an automatic operation may touch).
    Noop(String),
    /// Done another way than asked (the cell was gone, the tab was full).
    Retargeted(String),
    Refused(String),
}
impl Outcome {
    pub fn changed(&self) -> bool {
        matches!(self, Outcome::Applied(_) | Outcome::Retargeted(_))
    }
}

/// A project's document, open for changes: the tabs with a number for each cell, and each cell's
/// leaf (its `cell` id and what it shows) by that number.
#[derive(Clone, Debug)]
pub struct Doc {
    tabs: Tabs,
    leaves: HashMap<u32, Value>,
    next: u32,
    /// Keys this module does not change, kept as they were.
    rest: Map<String, Value>,
}

impl Doc {
    /// The document, or an empty one with one empty cell when it has no tabs yet (`id` names that
    /// cell and its tab).
    pub fn parse(v: &Value, id: &str) -> Doc {
        let mut leaves = HashMap::new();
        let mut next = 0u32;
        let mut list = vec![];
        for t in v["tabs"].as_array().into_iter().flatten().take(32) {
            let tree = Tree::from_json(t, &mut |leaf| {
                let n = next;
                next += 1;
                leaves.insert(n, leaf.clone());
                Some(n)
            });
            let Some(mut tree) = tree else { continue };
            tree.focus = 0;
            list.push(Tab {
                id: t["id"].as_str().unwrap_or_default().to_string(),
                name: t["name"]
                    .as_str()
                    .unwrap_or("tab")
                    .chars()
                    .take(40)
                    .collect(),
                pinned: t["pinned"] == true,
                tree,
            });
        }
        let names = |key: &str| {
            v[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|n| Some(n.as_str()?.to_string()))
                .collect()
        };
        let mut tabs = Tabs::new("main", 0);
        if list.is_empty() {
            leaves.insert(0, json!({"cell": format!("{id}-cell")}));
            next = 1;
            tabs.list[0].id = format!("{id}-tab");
        } else {
            tabs.list = list;
        }
        tabs.placed = names("placed");
        tabs.closed = names("closed");
        tabs.ids = v["agent_ids"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(n, i)| Some((n.clone(), i.as_str()?.to_string())))
            .collect();
        tabs.main = v["main"].as_str().map(String::from);
        tabs.settled = true;
        let mut rest = v.as_object().cloned().unwrap_or_default();
        for k in ["tabs", "placed", "closed", "agent_ids", "main"] {
            rest.remove(k);
        }
        Doc {
            tabs,
            leaves,
            next,
            rest,
        }
    }

    /// The document as the apps write it.
    pub fn to_json(&self) -> Value {
        let list: Vec<Value> = self
            .tabs
            .list
            .iter()
            .map(|t| {
                let mut v = t.tree.to_json(&|n| self.leaves[n].clone());
                if let Some(o) = v.as_object_mut() {
                    o.remove("focus");
                }
                v["id"] = json!(t.id);
                v["name"] = json!(t.name);
                v["pinned"] = json!(t.pinned);
                v
            })
            .collect();
        let sorted = |s: &HashSet<String>| {
            let mut v: Vec<&String> = s.iter().collect();
            v.sort();
            json!(v)
        };
        let ids: Map<String, Value> = self
            .tabs
            .ids
            .iter()
            .filter(|(n, _)| self.tabs.placed.contains(*n) || self.tabs.closed.contains(*n))
            .map(|(n, i)| (n.clone(), json!(i)))
            .collect();
        let mut v = Value::Object(self.rest.clone());
        v["tabs"] = json!(list);
        v["placed"] = sorted(&self.tabs.placed);
        v["closed"] = sorted(&self.tabs.closed);
        v["agent_ids"] = Value::Object(ids);
        v["main"] = json!(self.tabs.main);
        v
    }

    /// The cell `n` shows the document `shows` names in the other form (`doc` reader or `card`): it
    /// takes the form `shows` has, in the same place. The form's name when it changed.
    fn reform(&mut self, n: u32, shows: &Value, seq: u64) -> Option<&'static str> {
        let form = ["doc", "card"].iter().find(|k| shows.get(**k).is_some())?;
        let leaf = self.leaves.get(&n)?;
        if leaf.get(*form).is_some() {
            return None;
        }
        let mut next = shows.clone();
        next["cell"] = leaf["cell"].clone();
        next["at"] = json!(seq);
        self.leaves.insert(n, next);
        Some(if *form == "card" {
            "page card"
        } else {
            "reader"
        })
    }
    fn cid(&self, n: u32) -> &str {
        self.leaves[&n]["cell"].as_str().unwrap_or_default()
    }
    fn cell(&self, cid: &str) -> Option<u32> {
        self.tabs.cells().into_iter().find(|n| self.cid(*n) == cid)
    }
    fn tab(&self, id: &str) -> Option<usize> {
        self.tabs.list.iter().position(|t| t.id == id)
    }
    fn tab_of(&self, n: u32) -> Option<usize> {
        self.tabs.locate(n).map(|(t, _)| t)
    }
    fn agent(&self, n: u32) -> Option<&str> {
        let leaf = &self.leaves[&n];
        // Only the owner's own sessions are placed by role; another computer's is the person's.
        (leaf["machine"].as_str().unwrap_or_default().is_empty())
            .then(|| leaf["agent"].as_str())
            .flatten()
    }
    fn empty(&self, n: u32) -> bool {
        let leaf = &self.leaves[&n];
        ["agent", "doc", "gallery", "card"]
            .iter()
            .all(|k| leaf.get(*k).is_none())
    }
    /// Whether a cell shows the session (one of the owner's own).
    pub fn has_cell(&self, agent: &str) -> bool {
        self.cell_of(agent).is_some()
    }
    /// The id (`cid`) of the cell that shows the session, if one does.
    pub fn cell_id_of(&self, agent: &str) -> Option<String> {
        Some(self.cid(self.cell_of(agent)?).to_string())
    }
    /// The sessions that have had a place, those the person took out, and their registration ids.
    pub fn marks(&self) -> (&HashSet<String>, &HashSet<String>, &HashMap<String, String>) {
        (&self.tabs.placed, &self.tabs.closed, &self.tabs.ids)
    }
    pub fn arranged_main(&self) -> Option<&str> {
        self.tabs.main.as_deref()
    }
    /// The project's one cell for the documents agents open (`auto.open_doc` filled it last) and the
    /// document it shows, while it still shows that: a cell the person filled is never this.
    pub fn agent_doc(&self) -> Option<(u32, String)> {
        let a = self.rest.get("agent_doc")?;
        let (cid, id) = (a["cell"].as_str()?, a["id"].as_str()?);
        let n = self.cell(cid)?;
        ["doc", "card"]
            .iter()
            .any(|k| self.leaves[&n][*k]["id"] == id)
            .then(|| (n, id.to_string()))
    }
    /// Record the agents' document cell, with the tab made for it when one was (`tab`): that tab
    /// takes the name of each document the cell shows while it holds the cell alone.
    fn set_agent_doc(&mut self, n: u32, doc: &str, tab: Option<String>) {
        let cell = self.cid(n).to_string();
        self.rest.insert(
            "agent_doc".into(),
            json!({"cell": cell, "id": doc, "tab": tab}),
        );
    }
    /// The tab made for the agents' document cell, if one was.
    fn agent_doc_tab(&self) -> Option<String> {
        let a = self.rest.get("agent_doc")?;
        a["tab"].as_str().map(String::from)
    }
    /// The `cell` id of cell `n`.
    pub fn cell_id(&self, n: u32) -> &str {
        self.cid(n)
    }
    /// When the document was made (seconds): the `pctl show --open` asks before it were not for it.
    pub fn opens_from(&self) -> Option<u64> {
        self.rest.get("opens_from").and_then(Value::as_u64)
    }
    /// The last `pctl show --open` of a document acted on (its `open_seq`); an older app's key
    /// carries a computer label before the id.
    pub fn opened(&self, doc: &str) -> u64 {
        let older = format!("/{doc}");
        self.rest
            .get("opens")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter(|(k, _)| *k == doc || k.ends_with(&older))
            .filter_map(|(_, n)| n.as_u64())
            .max()
            .unwrap_or(0)
    }
    /// The last `pctl place` request acted on; none in a document that never had one recorded.
    pub fn applied_places(&self) -> Option<u64> {
        self.rest.get("applied_places").and_then(Value::as_u64)
    }
    fn cell_of(&self, agent: &str) -> Option<u32> {
        self.tabs
            .cells()
            .into_iter()
            .find(|n| self.agent(*n) == Some(agent))
    }
    /// A new cell showing `shows` (an object of leaf fields), with this `cell` id, placed `at`.
    fn new_cell(&mut self, cid: &str, shows: Option<&Value>, at: u64) -> u32 {
        let n = self.next;
        self.next += 1;
        let mut leaf = shows.cloned().filter(Value::is_object).unwrap_or(json!({}));
        leaf.as_object_mut().unwrap().remove("auto_placed");
        leaf["cell"] = json!(cid);
        leaf["at"] = json!(at);
        self.leaves.insert(n, leaf);
        n
    }
    fn placed_at(&self, n: u32) -> u64 {
        self.leaves[&n]["at"].as_u64().unwrap_or(0)
    }
    fn in_use(&self, ctx: &Ctx, n: u32) -> bool {
        ctx.in_use.contains(self.cid(n))
    }
    fn role(&self, ctx: &Ctx, n: u32) -> Option<Role> {
        Some(ctx.session(self.agent(n)?)?.role)
    }
    /// The session is placed (and no longer closed), with its registration id.
    fn note_placed(&mut self, ctx: &Ctx, name: &str) {
        self.tabs.placed.insert(name.into());
        self.tabs.closed.remove(name);
        if let Some(s) = ctx.session(name).filter(|s| !s.agent_id.is_empty()) {
            self.tabs.ids.insert(name.into(), s.agent_id.clone());
        }
    }
    /// The person took the session out: it is not put back.
    fn note_closed(&mut self, ctx: &Ctx, name: &str) {
        self.tabs.closed.insert(name.into());
        if let Some(s) = ctx.session(name).filter(|s| !s.agent_id.is_empty()) {
            self.tabs.ids.insert(name.into(), s.agent_id.clone());
        }
    }
    /// Take cell `n` out of its tab (an emptied tab goes, never the last one).
    fn remove(&mut self, n: u32) -> bool {
        let gone = self.tabs.remove_cell(n);
        if gone {
            self.leaves.remove(&n);
        }
        gone
    }
    /// The same cell, moved to a workers tab with room (or a new one). False when it may not go:
    /// in a pinned tab, already in a workers tab, or the only cell there is.
    fn send_away(&mut self, n: u32, id: &str) -> bool {
        let Some(t) = self.tab_of(n) else {
            return false;
        };
        if self.tabs.list[t].pinned || workers_number(&self.tabs.list[t].name).is_some() {
            return false;
        }
        if !self.tabs.remove_cell(n) {
            return false;
        }
        match self.tabs.workers_room() {
            Some(w) => {
                self.tabs.add_cell(w, n, AREA);
            }
            None => {
                let name = self.tabs.next_workers_name();
                let at = self.tabs.list.len();
                self.tabs.insert_tab(at, &name, n);
                self.tabs.list[at].id = format!("{id}-{name}");
            }
        }
        true
    }
    /// A place in tab `t` made by sending its oldest-placed worker away (not `keep`, not a cell in
    /// use). Whether there is room now.
    fn make_room(&mut self, ctx: &Ctx, t: usize, keep: u32, id: &str) -> bool {
        if self.tabs.list[t].pinned {
            return false;
        }
        let pick = self.tabs.list[t]
            .tree
            .leaves()
            .into_iter()
            .copied()
            .filter(|c| *c != keep && !self.in_use(ctx, *c))
            .filter(|c| self.role(ctx, *c) == Some(Role::Worker))
            .min_by_key(|c| self.placed_at(*c));
        pick.is_some_and(|c| self.send_away(c, id))
    }

    /// Apply one operation. `id` is the operation's id (new ids come from it), `seq` the sequence
    /// it gets, kept on cells as their placing order.
    pub fn apply(&mut self, op: &Op, id: &str, seq: u64, ctx: &Ctx) -> Outcome {
        let out = self.apply_op(op, id, seq, ctx);
        if matches!(out, Outcome::Refused(_)) {
            return out;
        }
        // Manual placement relinquishes owner management; this survives later owner passes.
        let cells: Vec<u32> = match op {
            Op::TabNew { tab, .. }
            | Op::TabSet { tab, .. }
            | Op::TabMove { tab, .. }
            | Op::SplitRatio { tab, .. } => self
                .tab(tab)
                .map(|t| {
                    self.tabs.list[t]
                        .tree
                        .leaves()
                        .into_iter()
                        .copied()
                        .collect()
                })
                .unwrap_or_default(),
            Op::CellSplit { cell, new, .. } | Op::CellBeside { cell, new, .. } => [cell, new]
                .into_iter()
                .filter_map(|c| self.cell(c))
                .collect(),
            Op::CellShow { cell, .. } | Op::CellMove { cell, .. } => {
                self.cell(cell).into_iter().collect()
            }
            Op::PlaceRequest { by, who, away } => [Some(who), (!away).then_some(by)]
                .into_iter()
                .flatten()
                .filter_map(|a| self.cell_of(a))
                .collect(),
            _ => vec![],
        };
        let mut changed = false;
        for n in cells {
            changed |= self
                .leaves
                .get_mut(&n)
                .and_then(Value::as_object_mut)
                .is_some_and(|l| l.remove("auto_placed").is_some());
        }
        match out {
            Outcome::Noop(say) if changed => Outcome::Applied(say),
            _ => out,
        }
    }
    fn apply_op(&mut self, op: &Op, id: &str, seq: u64, ctx: &Ctx) -> Outcome {
        use Outcome::*;
        match op {
            Op::TabNew {
                tab,
                name,
                after,
                cell,
                shows,
            } => {
                if self.tab(tab).is_some() {
                    return Noop("the tab is there".into());
                }
                let at = after
                    .as_deref()
                    .and_then(|a| self.tab(a))
                    .map_or(self.tabs.list.len(), |t| t + 1);
                let n = self.new_cell(cell, shows.as_ref(), seq);
                let t = self.tabs.insert_tab(at, name, n);
                self.tabs.list[t].id = tab.clone();
                self.shown(ctx, n);
                Applied(format!("opened {name}"))
            }
            Op::TabClose { tab } => {
                let Some(t) = self.tab(tab) else {
                    return Noop("the tab is gone".into());
                };
                if self.tabs.list.len() < 2 {
                    return Refused("the last tab cannot be closed".into());
                }
                let cells: Vec<u32> = self.tabs.list[t]
                    .tree
                    .leaves()
                    .into_iter()
                    .copied()
                    .collect();
                for n in &cells {
                    if let Some(a) = self.agent(*n).map(String::from) {
                        self.note_closed(ctx, &a);
                    }
                }
                let name = self.tabs.list[t].name.clone();
                self.tabs.remove_tab(t);
                for n in cells {
                    self.leaves.remove(&n);
                }
                Applied(format!("closed {name}"))
            }
            Op::TabRename { tab, name } => match self.tab(tab) {
                None => Refused("the tab was closed".into()),
                Some(t) if self.tabs.list[t].name == *name => Noop("already so".into()),
                Some(t) => {
                    self.tabs.list[t].name = name.chars().take(40).collect();
                    Applied(format!("renamed the tab to {name}"))
                }
            },
            Op::TabMove { tab, after } => {
                let Some(from) = self.tab(tab) else {
                    return Refused("the tab was closed".into());
                };
                let t = self.tabs.list.remove(from);
                let to = after
                    .as_deref()
                    .and_then(|a| self.tab(a))
                    .map_or(0, |a| a + 1);
                self.tabs.list.insert(to, t);
                if to == from {
                    return Noop("already so".into());
                }
                Applied("moved the tab".into())
            }
            Op::TabPin { tab, pinned } => match self.tab(tab) {
                None => Refused("the tab was closed".into()),
                Some(t) if self.tabs.list[t].pinned == *pinned => Noop("already so".into()),
                Some(t) => {
                    self.tabs.list[t].pinned = *pinned;
                    Applied(if *pinned { "pinned" } else { "unpinned" }.into())
                }
            },
            Op::CellSplit {
                cell,
                down,
                new,
                shows,
            } => {
                let Some(n) = self.cell(cell) else {
                    return Refused("the cell was closed".into());
                };
                let (t, i) = self.tabs.locate(n).expect("a cell of the document");
                if self.tabs.list[t].tree.len() >= 4 {
                    return Refused("a tab holds four cells".into());
                }
                let m = self.new_cell(new, shows.as_ref(), seq);
                let tree = &mut self.tabs.list[t].tree;
                tree.focus = i;
                tree.split(if *down { Dir::Down } else { Dir::Right }, m);
                tree.focus = 0;
                self.shown(ctx, m);
                Applied("split".into())
            }
            Op::CellClose { cell } => {
                let Some(n) = self.cell(cell) else {
                    return Noop("the cell is gone".into());
                };
                let agent = self.agent(n).map(String::from);
                if self.tabs.list.len() < 2 && self.tabs.list[0].tree.len() < 2 {
                    return Refused("the last cell cannot be closed".into());
                }
                self.remove(n);
                if let Some(a) = agent {
                    self.note_closed(ctx, &a);
                }
                Applied("closed the cell".into())
            }
            Op::CellShow { cell, shows } => {
                let Some(n) = self.cell(cell) else {
                    // The cell went meanwhile: the person still wants it shown.
                    let name = self.tabs.next_tab_name();
                    let at = self.tabs.list.len();
                    let m = self.new_cell(&format!("{id}-cell"), Some(shows), seq);
                    let t = self.tabs.insert_tab(at, &name, m);
                    self.tabs.list[t].id = format!("{id}-tab");
                    self.shown(ctx, m);
                    return Retargeted(format!("the cell was closed: opened {name}"));
                };
                let mut leaf = shows.clone();
                leaf["cell"] = json!(cell);
                leaf["at"] = json!(seq);
                self.leaves.insert(n, leaf);
                self.shown(ctx, n);
                Applied("shown".into())
            }
            Op::CellBeside { cell, new, shows } => {
                let m = self.new_cell(new, Some(shows), seq);
                let placed = self.cell(cell).is_some_and(|n| {
                    let t = self.tab_of(n).expect("a cell of the document");
                    self.tabs.add_beside(t, n, m, AREA)
                });
                self.shown(ctx, m);
                if placed {
                    return Applied("shown beside".into());
                }
                let name = self.tabs.next_tab_name();
                let at = self.tabs.list.len();
                let t = self.tabs.insert_tab(at, &name, m);
                self.tabs.list[t].id = format!("{id}-tab");
                Retargeted(format!("The tab holds four cells: opened {name}"))
            }
            Op::CellMove { cell, to_tab } => {
                let (Some(n), Some(to)) = (self.cell(cell), self.tab(to_tab)) else {
                    return Refused("the cell or the tab was closed".into());
                };
                if self.tab_of(n) == Some(to) {
                    return Noop("already there".into());
                }
                match self
                    .tabs
                    .dock(&Carry::Pane(n), &Drop::Tab(to_tab.clone()), AREA)
                {
                    Ok(true) => Applied("moved the cell".into()),
                    Ok(false) => Noop("already there".into()),
                    Err(why) => Refused(why.into()),
                }
            }

            Op::SplitRatio { tab, path, ratio } => match self.tab(tab) {
                None => Refused("the tab was closed".into()),
                Some(t) => {
                    self.tabs.list[t].tree.set_ratio(path, *ratio);
                    Applied("resized".into())
                }
            },
            Op::Place { agent } => self.place(ctx, agent, id, seq),
            Op::Release { agent } => {
                let Some(s) = ctx.session(agent) else {
                    return Noop("not a session".into());
                };
                if !s.stopped || s.role == Role::Main {
                    return Noop("runs, or is the main".into());
                }
                let Some(n) = self.cell_of(agent) else {
                    return Noop("holds no cell".into());
                };
                let t = self.tab_of(n).expect("a cell of the document");
                if self.tabs.list[t].pinned || !auto_tab(&self.tabs.list[t].name) {
                    return Noop("its tab is the person's".into());
                }
                if self.in_use(ctx, n) {
                    return Noop("a person is in its cell".into());
                }
                if !self.remove(n) {
                    return Noop("the only cell".into());
                }
                self.tabs.placed.remove(agent);
                self.tabs.ids.remove(agent);
                Applied(format!("{agent} stopped: its cell is free"))
            }
            Op::Prune { agent } => {
                let cells: Vec<u32> = self
                    .tabs
                    .cells()
                    .into_iter()
                    .filter(|n| self.agent(*n) == Some(agent.as_str()))
                    .filter(|n| self.tab_of(*n).is_some_and(|t| !self.tabs.list[t].pinned))
                    .collect();
                let had = self.tabs.placed.remove(agent) | self.tabs.closed.remove(agent);
                self.tabs.ids.remove(agent);
                let mut freed = false;
                for n in cells {
                    freed |= self.remove(n);
                }
                if freed || had {
                    Applied(format!("{agent} is gone"))
                } else {
                    Noop("nothing of it".into())
                }
            }
            Op::ArrangeMain => self.arrange_main(ctx, id),
            Op::TidyWorkers => self.tidy_workers(ctx, true),
            Op::AutoTidyWorkers => self.tidy_workers(ctx, false),
            Op::Rename { from, to } => {
                let cells: Vec<u32> = self
                    .tabs
                    .cells()
                    .into_iter()
                    .filter(|n| self.agent(*n) == Some(from.as_str()))
                    .collect();
                for n in &cells {
                    if let Some(leaf) = self.leaves.get_mut(n) {
                        leaf["agent"] = json!(to);
                    }
                }
                let mut had = !cells.is_empty();
                for set in [&mut self.tabs.placed, &mut self.tabs.closed] {
                    if set.remove(from) {
                        set.insert(to.clone());
                        had = true;
                    }
                }
                if let Some(i) = self.tabs.ids.remove(from) {
                    self.tabs.ids.insert(to.clone(), i);
                }
                if self.tabs.main.as_deref() == Some(from.as_str()) {
                    self.tabs.main = Some(to.clone());
                    had = true;
                }
                if had {
                    Applied(format!("{from} is now {to}"))
                } else {
                    Noop("nothing of it".into())
                }
            }
            Op::PlaceRequest { by, who, away } => self.place_request(ctx, by, who, *away, id, seq),
            Op::OpenDoc {
                by,
                shows,
                tab,
                name,
            } => {
                let what = ["doc", "card"].iter().find_map(|k| shows.get(*k));
                let open = self.tabs.cells().into_iter().find(|n| {
                    ["doc", "card"]
                        .iter()
                        .any(|k| self.leaves[n].get(*k).is_some_and(|v| Some(v) == what))
                });
                if let Some(n) = open {
                    // Shown again with its kind changed (a fragment that was text is a page now): the
                    // cell takes the new form instead of staying as it was opened.
                    if let Some(form) = self.reform(n, shows, seq) {
                        return Applied(format!("{name} in {} is a {form} now", self.cid(n)));
                    }
                    return Noop(format!("{name} is open in {}", self.cid(n)));
                }
                let doc_id = what
                    .and_then(|w| w["id"].as_str())
                    .unwrap_or_default()
                    .to_string();
                // A project has one cell for the documents agents open: it takes this one, unless
                // a person is in it or its tab is pinned (then a cell of its own, as below).
                if let Some((n, _)) = self.agent_doc() {
                    let t = self.tab_of(n).expect("a cell of the document");
                    if !self.in_use(ctx, n) && !self.tabs.list[t].pinned {
                        let mut leaf = shows.clone();
                        leaf["cell"] = json!(self.cid(n));
                        leaf["at"] = json!(seq);
                        self.leaves.insert(n, leaf);
                        let made = self.agent_doc_tab();
                        self.set_agent_doc(n, &doc_id, made.clone());
                        // A tab made for the earlier document alone takes this one's name.
                        let tab = &mut self.tabs.list[t];
                        if made.as_deref() == Some(tab.id.as_str()) && tab.tree.len() == 1 {
                            tab.name = name.clone();
                        }
                        return Applied(format!("{by} opened {name} in the document cell"));
                    }
                }
                let near = self.cell_of(by).filter(|_| !tab);
                if let Some(mine) = near {
                    let t = self.tab_of(mine).expect("a cell of the document");
                    let full = self.tabs.list[t].tree.len() >= 4;
                    let room =
                        !self.tabs.list[t].pinned && (!full || self.make_room(ctx, t, mine, id));
                    if room {
                        let t = self.tab_of(mine).expect("a cell of the document");
                        let m = self.new_cell(&format!("{id}-cell"), Some(shows), seq);
                        if self.tabs.add_doc_beside(t, mine, m, AREA) {
                            self.set_agent_doc(m, &doc_id, None);
                            return Applied(format!("{by} opened {name} beside it"));
                        }
                        self.leaves.remove(&m);
                    }
                }
                let m = self.new_cell(&format!("{id}-cell"), Some(shows), seq);
                let at = self.tabs.list.len();
                let t = self.tabs.insert_tab(at, name, m);
                self.tabs.list[t].id = format!("{id}-tab");
                self.set_agent_doc(m, &doc_id, Some(format!("{id}-tab")));
                Applied(if by.is_empty() {
                    format!("{name} opened in a tab")
                } else {
                    format!("{by} put {name} in a tab")
                })
            }
            Op::ReformDoc { shows, name } => {
                let what = ["doc", "card"].iter().find_map(|k| shows.get(*k));
                let open = self.tabs.cells().into_iter().find(|n| {
                    ["doc", "card"]
                        .iter()
                        .any(|k| self.leaves[n].get(*k).is_some_and(|v| Some(v) == what))
                });
                match open.and_then(|n| self.reform(n, shows, seq).map(|f| (n, f))) {
                    Some((n, form)) => {
                        Applied(format!("{name} in {} is a {form} now", self.cid(n)))
                    }
                    None => Noop("already as its kind asks".into()),
                }
            }
            Op::CloseDoc { cell, name } => {
                let Some((n, _)) = self.agent_doc().filter(|(n, _)| self.cid(*n) == cell) else {
                    return Noop("not the agents' document cell any more".into());
                };
                let t = self.tab_of(n).expect("a cell of the document");
                if self.in_use(ctx, n) || self.tabs.list[t].pinned {
                    return Noop("a person is in it, or its tab is pinned".into());
                }
                self.rest.remove("agent_doc");
                if !self.remove(n) {
                    self.leaves.insert(n, json!({"cell": cell}));
                }
                Applied(format!("{name} closed: read, and left"))
            }
            Op::TabSet {
                tab,
                tree,
                name,
                after,
            } => self.tab_set(ctx, tab, tree, name.as_deref(), after.as_deref(), seq),
            Op::Marks {
                placed,
                unplaced,
                closed,
                unclosed,
                ids,
                main,
                applied_places,
                opens,
            } => {
                let before = (
                    self.tabs.placed.clone(),
                    self.tabs.closed.clone(),
                    self.tabs.ids.clone(),
                    self.tabs.main.clone(),
                    self.rest.clone(),
                );
                if let Some(n) = applied_places {
                    let was = self.rest.get("applied_places").and_then(Value::as_u64);
                    self.rest
                        .insert("applied_places".into(), json!(was.unwrap_or(0).max(*n)));
                }
                if !opens.is_empty() {
                    let mut all = self
                        .rest
                        .get("opens")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    for (k, n) in opens {
                        let was = all.get(k).and_then(Value::as_u64).unwrap_or(0);
                        all.insert(k.clone(), json!(n.as_u64().unwrap_or(0).max(was)));
                    }
                    self.rest.insert("opens".into(), Value::Object(all));
                }
                self.tabs.placed.extend(placed.iter().cloned());
                self.tabs.closed.extend(closed.iter().cloned());
                for n in unplaced {
                    self.tabs.placed.remove(n);
                }
                for n in unclosed {
                    self.tabs.closed.remove(n);
                }
                for (n, i) in ids {
                    if let Some(i) = i.as_str() {
                        self.tabs.ids.insert(n.clone(), i.to_string());
                    }
                }
                if main.is_some() {
                    self.tabs.main = main.clone();
                }
                let after = (
                    self.tabs.placed.clone(),
                    self.tabs.closed.clone(),
                    self.tabs.ids.clone(),
                    self.tabs.main.clone(),
                    self.rest.clone(),
                );
                if before == after {
                    Noop("already so".into())
                } else {
                    Applied("recorded".into())
                }
            }
            Op::DropEmptyWorkers => {
                let gone: Vec<String> = self
                    .tabs
                    .list
                    .iter()
                    .filter(|t| !t.pinned && workers_number(&t.name).is_some())
                    .filter(|t| {
                        t.tree
                            .leaves()
                            .iter()
                            .all(|c| self.empty(**c) && !self.in_use(ctx, **c))
                    })
                    .map(|t| t.id.clone())
                    .collect();
                let mut dropped = 0;
                for tab in gone {
                    if self.tabs.list.len() < 2 {
                        break;
                    }
                    if let Some(t) = self.tab(&tab) {
                        let cells: Vec<u32> = self.tabs.list[t]
                            .tree
                            .leaves()
                            .into_iter()
                            .copied()
                            .collect();
                        self.tabs.remove_tab(t);
                        for n in cells {
                            self.leaves.remove(&n);
                        }
                        dropped += 1;
                    }
                }
                if dropped > 0 {
                    Applied(format!("{dropped} empty workers tab(s) gone"))
                } else {
                    Noop("none".into())
                }
            }
        }
    }

    /// `tab.set`: the tab's cells become `tree` (cells keep their placing order by `cell` id), or
    /// a new tab holds them. A session they show leaves any other cell of the project.
    fn tab_set(
        &mut self,
        ctx: &Ctx,
        tab: &str,
        tree: &Value,
        name: Option<&str>,
        after: Option<&str>,
        seq: u64,
    ) -> Outcome {
        use Outcome::*;
        let was: HashMap<String, u64> = self
            .tabs
            .cells()
            .into_iter()
            .map(|n| (self.cid(n).to_string(), self.placed_at(n)))
            .collect();
        let mut fresh: Vec<(u32, Value)> = vec![];
        let mut next = self.next;
        let parsed = Tree::from_json(&json!({"tree": tree}), &mut |leaf| {
            let cid = leaf["cell"].as_str().filter(|c| !c.is_empty())?;
            let mut leaf = leaf.clone();
            leaf["at"] = json!(was.get(cid).copied().unwrap_or(seq));
            fresh.push((next, leaf));
            next += 1;
            Some(next - 1)
        });
        let Some(mut parsed) = parsed else {
            return Refused("not a layout of cells".into());
        };
        parsed.focus = 0;
        let leaf_of = |n: &u32| -> Value {
            fresh
                .iter()
                .find(|(m, _)| m == n)
                .map(|(_, l)| l.clone())
                .unwrap_or_default()
        };
        let strip = |mut v: Value| {
            if let Some(o) = v.as_object_mut() {
                o.remove("focus");
            }
            v
        };
        if let Some(t) = self.tab(tab)
            && strip(self.tabs.list[t].tree.to_json(&|n| self.leaves[n].clone()))
                == strip(parsed.to_json(&leaf_of))
        {
            return Noop("already so".into());
        }
        self.next = next;
        let new: Vec<u32> = fresh.iter().map(|(n, _)| *n).collect();
        for (n, leaf) in fresh {
            self.leaves.insert(n, leaf);
        }
        match self.tab(tab) {
            Some(t) => {
                let old: Vec<u32> = self.tabs.list[t]
                    .tree
                    .leaves()
                    .into_iter()
                    .copied()
                    .collect();
                self.tabs.list[t].tree = parsed;
                for n in old {
                    self.leaves.remove(&n);
                }
            }
            None => {
                // After `after`; none: first (as `tab.move`). A tab `after` names that is gone: last.
                let at = match after {
                    None => 0,
                    Some(a) => self.tab(a).map_or(self.tabs.list.len(), |t| t + 1),
                };
                let name = name.map_or_else(|| self.tabs.next_tab_name(), String::from);
                let mut t = Tab::new(&name, parsed);
                t.id = tab.to_string();
                self.tabs.list.insert(at, t);
            }
        }
        // A cell moved here from another tab leaves that one.
        let here: HashSet<String> = new.iter().map(|n| self.cid(*n).to_string()).collect();
        let twins: Vec<u32> = self
            .tabs
            .cells()
            .into_iter()
            .filter(|n| !new.contains(n) && here.contains(self.cid(*n)))
            .collect();
        for n in twins {
            if !self.remove(n) {
                self.leaves.insert(n, json!({"cell": format!("{tab}-{n}")}));
            }
        }
        for n in new {
            if self.leaves.contains_key(&n) {
                self.shown(ctx, n);
            }
        }
        Applied("changed the tab's cells".into())
    }

    /// A cell now shows `n`'s leaf: a session there is placed (and no longer closed), and it is
    /// in no other cell of the project.
    fn shown(&mut self, ctx: &Ctx, n: u32) {
        let Some(agent) = self.agent(n).map(String::from) else {
            return;
        };
        let others: Vec<u32> = self
            .tabs
            .cells()
            .into_iter()
            .filter(|m| *m != n && self.agent(*m) == Some(agent.as_str()))
            .collect();
        for m in others {
            if !self.remove(m) {
                let cid = self.cid(m).to_string();
                self.leaves.insert(m, json!({"cell": cid}));
            }
        }
        self.note_placed(ctx, &agent);
    }

    /// A session gets its place by role: a main the first tab (`main`), a terminal the first tab
    /// with room that is the person's, a worker a workers tab (four to a tab). Not one that has a
    /// cell, that the person closed, or that is stopped (but the main).
    fn place(&mut self, ctx: &Ctx, agent: &str, id: &str, seq: u64) -> Outcome {
        use Outcome::*;
        let Some(s) = ctx.session(agent) else {
            return Noop("not a session".into());
        };
        if self.cell_of(agent).is_some() {
            return Noop("already has a cell".into());
        }
        if self.tabs.closed.contains(agent) {
            return Noop("the person closed it".into());
        }
        if s.stopped && s.role != Role::Main {
            return Noop("stopped".into());
        }
        let role = s.role;
        let shows = json!({"machine": "", "agent": agent});
        // The only cell of a project with nothing in it yet: whatever comes first takes it.
        if let [tab] = &self.tabs.list[..]
            && let [only] = tab.tree.leaves()[..]
            && self.empty(*only)
        {
            let n = *only;
            let mut leaf = shows;
            leaf["cell"] = json!(self.cid(n));
            leaf["at"] = json!(seq);
            leaf["auto_placed"] = json!(true);
            self.leaves.insert(n, leaf);
            self.tabs.list[0].name = match role {
                Role::Worker => "workers 1".into(),
                _ => "main".into(),
            };
            self.note_placed(ctx, agent);
            return Applied(format!("placed {agent}"));
        }
        let n = self.new_cell(&format!("{id}-cell"), Some(&shows), seq);
        self.leaves.get_mut(&n).unwrap()["auto_placed"] = json!(true);
        let room = |t: &Tab| !t.pinned && workers_number(&t.name).is_none() && t.tree.len() < 4;
        let at = self.tabs.list.len();
        let t = match role {
            Role::Main
                if self
                    .tabs
                    .list
                    .first()
                    .is_some_and(|t| t.name == "main" && room(t)) =>
            {
                self.tabs.add_cell(0, n, AREA);
                0
            }
            Role::Main => self.tabs.insert_tab(0, "main", n),
            Role::Terminal => match self.tabs.list.iter().position(room) {
                Some(t) => {
                    self.tabs.add_cell(t, n, AREA);
                    t
                }
                None => {
                    let name = self.tabs.next_tab_name();
                    self.tabs.insert_tab(at, &name, n)
                }
            },
            Role::Worker => match self.tabs.workers_room() {
                Some(t) => {
                    self.tabs.add_cell(t, n, AREA);
                    t
                }
                None => {
                    let name = self.tabs.next_workers_name();
                    self.tabs.insert_tab(at, &name, n)
                }
            },
        };
        if self.tabs.list[t].id.is_empty() || self.tabs.list[t].tree.len() == 1 {
            self.tabs.list[t].id = format!("{id}-tab");
        }
        self.note_placed(ctx, agent);
        Applied(format!("placed {agent}"))
    }

    fn tidy_workers(&mut self, ctx: &Ctx, explicit: bool) -> Outcome {
        let selected: HashSet<String> = self
            .tabs
            .list
            .iter()
            .filter(|t| !t.pinned && workers_number(&t.name).is_some())
            .filter(|t| {
                explicit
                    || t.tree
                        .leaves()
                        .iter()
                        .all(|n| self.leaves[n]["auto_placed"] == true)
            })
            .filter(|t| {
                explicit
                    || (!ctx.viewed_tabs.contains(&t.id)
                        && !t.tree.leaves().iter().any(|n| self.in_use(ctx, **n)))
            })
            .filter(|t| {
                t.tree
                    .leaves()
                    .iter()
                    .all(|n| self.role(ctx, **n) == Some(Role::Worker) || self.empty(**n))
            })
            .map(|t| t.id.clone())
            .collect();
        let mut cells: Vec<u32> = self
            .tabs
            .list
            .iter()
            .filter(|t| selected.contains(&t.id))
            .flat_map(|t| t.tree.leaves().into_iter().copied())
            .filter(|n| self.role(ctx, *n) == Some(Role::Worker))
            .collect();
        cells.sort_by(|a, b| {
            self.agent(*a)
                .cmp(&self.agent(*b))
                .then(self.cid(*a).cmp(self.cid(*b)))
        });
        let before: HashMap<u32, (String, usize)> = cells
            .iter()
            .map(|n| {
                let (t, i) = self.tabs.locate(*n).expect("a cell of the document");
                (*n, (self.tabs.list[t].id.clone(), i))
            })
            .collect();
        let before_tabs = self.tabs.list.len();
        if !self.tabs.pack_workers(&selected, &cells) {
            return Outcome::Noop("No workers moved".into());
        }
        let kept: HashSet<u32> = self.tabs.cells().into_iter().collect();
        self.leaves.retain(|n, _| kept.contains(n));
        let moved: Vec<String> = cells
            .iter()
            .filter_map(|n| {
                let (t, i) = self.tabs.locate(*n)?;
                (before[n] != (self.tabs.list[t].id.clone(), i)).then(|| {
                    format!(
                        "{} to {}",
                        self.agent(*n).unwrap_or_default(),
                        self.tabs.list[t].name
                    )
                })
            })
            .collect();
        let mut say = if moved.is_empty() {
            "Tidied workers grid".into()
        } else {
            format!("Tidied workers: {}", moved.join(", "))
        };
        let dropped = before_tabs - self.tabs.list.len();
        if dropped > 0 {
            say += &format!("; removed {dropped} empty workers tab(s)");
        }
        Outcome::Applied(say)
    }

    /// A newly assigned main gets a lone first tab, preserving every other cell and its identity.
    fn arrange_main(&mut self, ctx: &Ctx, _id: &str) -> Outcome {
        use Outcome::*;
        let Some(main) = ctx.main() else {
            return Noop("no main".into());
        };
        let key = if main.agent_id.is_empty() {
            main.name.clone()
        } else {
            main.agent_id.clone()
        };
        if self.tabs.main.as_deref() == Some(key.as_str()) {
            return Noop("arranged".into());
        }
        let before = self.to_json()["tabs"].clone();
        if self.cell_of(&main.name).is_none() {
            self.tabs.closed.remove(&main.name);
            self.place(ctx, &main.name, &format!("{key}-main"), 0);
        }
        let Some(cell) = self.cell_of(&main.name) else {
            return Noop("the main has no cell".into());
        };
        self.tabs.promote_main(cell, &key);
        if self.to_json()["tabs"] != before {
            Applied(format!("{} is now main: moved to the main tab", main.name))
        } else {
            Noop("nothing to move".into())
        }
    }

    /// `pctl place`, as `place_worker` does it: `who` beside `by` (making room by sending the
    /// oldest worker there away), or away to a workers tab.
    fn place_request(
        &mut self,
        ctx: &Ctx,
        by: &str,
        who: &str,
        away: bool,
        id: &str,
        seq: u64,
    ) -> Outcome {
        use Outcome::*;
        if ctx.session(by).is_none() || ctx.session(who).is_none() {
            return Refused("no such session".into());
        }
        let Some(mine) = self.cell_of(by) else {
            return Refused(format!("{by} is not on screen"));
        };
        // A session the person took out stays out: an agent's ask does not undo the person.
        if !away && self.tabs.closed.contains(who) {
            return Refused(format!("{who} stays closed (closed by you)"));
        }
        let at = self.cell_of(who);
        if let Some(wc) = at {
            let wt = self.tab_of(wc).expect("a cell of the document");
            if self.tabs.list[wt].pinned {
                return Refused(format!("{} is in a pinned tab", self.tabs.list[wt].name));
            }
            if self.in_use(ctx, wc) {
                return Refused(format!("{who} is the cell being used"));
            }
        }
        if away {
            let Some(wc) = at else {
                return Noop(format!("{who} is not on screen"));
            };
            if self.send_away(wc, id) {
                let t = self.tab_of(wc).expect("a cell of the document");
                return Applied(format!("moved {who} to {}", self.tabs.list[t].name));
            }
            return Noop(format!("{who} is already in a workers tab"));
        }
        let t = self.tab_of(mine).expect("a cell of the document");
        if self.tabs.list[t].pinned {
            return Refused(format!("{} is pinned", self.tabs.list[t].name));
        }
        if at.and_then(|wc| self.tab_of(wc)) == Some(t) {
            return Noop(format!("{who} is already beside {by}"));
        }
        if self.tabs.list[t].tree.len() >= 4 && !self.make_room(ctx, t, mine, id) {
            return Refused("no room in the tab".into());
        }
        let cell = match at {
            Some(wc) => {
                if !self.tabs.remove_cell(wc) {
                    return Refused(format!("{who} cannot leave its tab"));
                }
                self.leaves.get_mut(&wc).expect("its leaf")["at"] = json!(seq);
                wc
            }
            None => self.new_cell(
                &format!("{id}-cell"),
                Some(&json!({"machine": "", "agent": who})),
                seq,
            ),
        };
        let t = self.tab_of(mine).expect("a cell of the document");
        if !self.tabs.add_beside(t, mine, cell, AREA) {
            return Refused("no room in the tab".into());
        }
        self.note_placed(ctx, who);
        Applied(format!("placed {who} beside {by}"))
    }
}

/// The operations (`{kind, args}`) that make `before`, the owner's document as an app last had
/// it, into `after`, the app's own: what the app sends instead of the whole document. A tab only
/// one side has is new or closed; a tab's name, pin, place and cells each go by their own
/// operation, so a change to one of them does not undo another device's change to another.
pub fn diff(before: &Value, after: &Value) -> Vec<Value> {
    let tabs = |d: &Value| d["tabs"].as_array().cloned().unwrap_or_default();
    let (b, a) = (tabs(before), tabs(after));
    let find = |l: &[Value], id: &Value| l.iter().find(|t| t["id"] == *id).cloned();
    // Trees compared without what only the owner adds (placing order) or a device keeps (focus).
    fn plain(n: &Value) -> Value {
        match n.get("split") {
            Some(_) => {
                json!({"split": n["split"], "ratio": n["ratio"], "a": plain(&n["a"]), "b": plain(&n["b"])})
            }
            None => {
                let mut l = n.clone();
                if let Some(o) = l.as_object_mut() {
                    o.remove("at");
                    o.remove("auto_placed");
                }
                l
            }
        }
    }
    let mut ops = vec![];
    let mut prev = Value::Null;
    for t in &a {
        match find(&b, &t["id"]) {
            None => {
                ops.push(json!({"kind": "tab.set", "args": {"tab": t["id"], "tree": t["tree"], "name": t["name"], "after": prev}}));
                if t["pinned"] == true {
                    ops.push(json!({"kind": "tab.pin", "args": {"tab": t["id"], "pinned": true}}));
                }
            }
            Some(o) => {
                if o["name"] != t["name"] {
                    ops.push(
                        json!({"kind": "tab.rename", "args": {"tab": t["id"], "name": t["name"]}}),
                    );
                }
                if (o["pinned"] == true) != (t["pinned"] == true) {
                    ops.push(json!({"kind": "tab.pin", "args": {"tab": t["id"], "pinned": t["pinned"] == true}}));
                }
                // With its name and place: if the owner's tab went meanwhile (its cells moved
                // elsewhere), it is made again as this app has it.
                if plain(&o["tree"]) != plain(&t["tree"]) {
                    ops.push(json!({"kind": "tab.set", "args": {"tab": t["id"], "tree": t["tree"], "name": t["name"], "after": prev}}));
                }
            }
        }
        prev = t["id"].clone();
    }
    // The order of the tabs both have: when it differs, each takes its place after the one before.
    let common = |l: &[Value], other: &[Value]| -> Vec<Value> {
        l.iter()
            .filter(|t| find(other, &t["id"]).is_some())
            .map(|t| t["id"].clone())
            .collect()
    };
    let (ob, oa) = (common(&b, &a), common(&a, &b));
    if ob != oa {
        let mut prev = Value::Null;
        for id in &oa {
            ops.push(json!({"kind": "tab.move", "args": {"tab": id, "after": prev}}));
            prev = id.clone();
        }
    }
    // Closed tabs after the new ones: the owner refuses to close its last tab, and a tab opened
    // and the old one closed before one send must not leave the old one there.
    for t in &b {
        if find(&a, &t["id"]).is_none() {
            ops.push(json!({"kind": "tab.close", "args": {"tab": t["id"]}}));
        }
    }
    let set = |d: &Value, k: &str| -> HashSet<String> {
        d[k].as_array()
            .into_iter()
            .flatten()
            .filter_map(|n| Some(n.as_str()?.to_string()))
            .collect()
    };
    let gain = |k: &str| -> Vec<String> {
        let mut v: Vec<String> = set(after, k).difference(&set(before, k)).cloned().collect();
        v.sort();
        v
    };
    let lose = |k: &str| -> Vec<String> {
        let mut v: Vec<String> = set(before, k).difference(&set(after, k)).cloned().collect();
        v.sort();
        v
    };
    let ids: Map<String, Value> = after["agent_ids"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(n, i)| before["agent_ids"][n.as_str()] != **i)
        .map(|(n, i)| (n.clone(), i.clone()))
        .collect();
    let main = after["main"].as_str().filter(|m| before["main"] != *m);
    let applied = after["applied_places"]
        .as_u64()
        .filter(|n| before["applied_places"].as_u64().is_none_or(|b| *n > b));
    let opens: Map<String, Value> = after["opens"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, n)| n.as_u64() > before["opens"][k.as_str()].as_u64())
        .map(|(k, n)| (k.clone(), n.clone()))
        .collect();
    let (placed, unplaced, closed, unclosed) = (
        gain("placed"),
        lose("placed"),
        gain("closed"),
        lose("closed"),
    );
    if !(placed.is_empty()
        && unplaced.is_empty()
        && closed.is_empty()
        && unclosed.is_empty()
        && ids.is_empty()
        && main.is_none()
        && applied.is_none()
        && opens.is_empty())
    {
        ops.push(json!({"kind": "marks", "args": {"placed": placed, "unplaced": unplaced, "closed": closed, "unclosed": unclosed, "ids": ids, "main": main, "applied_places": applied, "opens": opens}}));
    }
    ops
}

/// `ops` (from `diff`) made again on `theirs`, a newer document: what an app shows while its own
/// changes are on their way, on top of what others changed meanwhile.
pub fn rebase(theirs: &Value, ops: &[Value]) -> Value {
    let mut doc = Doc::parse(theirs, "rebase");
    for (i, o) in ops.iter().enumerate() {
        if let Ok(op) = serde_json::from_value::<Op>(o.clone()) {
            doc.apply(&op, &format!("rebase-{i}"), 0, &Ctx::default());
        }
    }
    doc.to_json()
}

/// `<project>-bash<n>`.
// shortcut: a name is how a terminal is told from a worker; a terminal named otherwise counts as
// a worker. Upgrade when `session add` records what a session is for.
pub(crate) fn is_terminal_name(project: &str, name: &str) -> bool {
    name.strip_prefix(project)
        .and_then(|r| r.strip_prefix("-bash"))
        .is_some_and(|n| {
            // `<project>-bash<n>` (the app's), or `<project>-bash-<run6>` (one an older pctl left).
            (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                || n.strip_prefix('-')
                    .is_some_and(|h| h.len() == 6 && h.bytes().all(|b| b.is_ascii_alphanumeric()))
        })
}

/// A tab the app names (`main`, `workers N`, `tab N`); a tab with another name is the person's.
fn auto_tab(name: &str) -> bool {
    name == "main" || workers_number(name).is_some() || name.starts_with("tab ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(sessions: &[(&str, Role)]) -> Ctx {
        Ctx {
            sessions: sessions
                .iter()
                .map(|(n, r)| Session {
                    name: n.to_string(),
                    agent_id: format!("id-{n}"),
                    role: *r,
                    stopped: false,
                })
                .collect(),
            in_use: HashSet::new(),
            viewed_tabs: HashSet::new(),
        }
    }
    fn place_all(doc: &mut Doc, ctx: &Ctx) {
        // The order `place_new` uses: main, terminals, workers.
        let mut s = ctx.sessions.clone();
        s.sort_by_key(|s| s.role as u8);
        for (i, s) in s.iter().enumerate() {
            doc.apply(
                &Op::Place {
                    agent: s.name.clone(),
                },
                &format!("op{i}"),
                i as u64,
                ctx,
            );
        }
    }
    /// Each tab's name and the sessions in its cells, sorted.
    fn tabs(doc: &Doc) -> Vec<(String, Vec<String>)> {
        doc.tabs
            .list
            .iter()
            .map(|t| {
                let mut a: Vec<String> = t
                    .tree
                    .leaves()
                    .iter()
                    .filter_map(|n| doc.agent(**n).map(String::from))
                    .collect();
                a.sort();
                (t.name.clone(), a)
            })
            .collect()
    }
    fn cid(doc: &Doc, agent: &str) -> String {
        doc.cid(doc.cell_of(agent).unwrap()).to_string()
    }
    fn workers(names: &[&'static str]) -> Vec<(&'static str, Role)> {
        names.iter().map(|n| (*n, Role::Worker)).collect()
    }

    #[test]
    fn a_worker_placed_beside_another_worker_stays_there_until_explicit_tidy() {
        let c = ctx(&[
            ("p-main", Role::Main),
            ("a", Role::Worker),
            ("b", Role::Worker),
            ("c", Role::Worker),
            ("d", Role::Worker),
            ("e", Role::Worker),
        ]);
        let mut doc = Doc::parse(&json!({}), "seed");
        place_all(&mut doc, &c);
        let beside = Op::PlaceRequest {
            by: "e".into(),
            who: "d".into(),
            away: false,
        };
        assert!(doc.apply(&beside, "beside", 20, &c).changed());
        let together = |doc: &Doc| {
            doc.tab_of(doc.cell_of("d").unwrap()) == doc.tab_of(doc.cell_of("e").unwrap())
        };
        assert!(together(&doc), "placement itself worked");
        for seq in 21..24 {
            doc.apply(&Op::AutoTidyWorkers, "auto-tidy", seq, &c);
            assert!(together(&doc), "automatic tidy undid the placement");
            doc = Doc::parse(&doc.to_json(), "reloaded");
        }
        assert!(doc.apply(&Op::TidyWorkers, "explicit", 24, &c).changed());
        assert!(!together(&doc), "explicit Tidy repacks all workers");
    }
    #[test]
    fn automatic_tidy_waits_for_the_whole_viewed_tab_and_keeps_pins_terminals_and_main() {
        let mut list = workers(&["a", "b", "c", "d", "e", "f", "g", "pinned"]);
        list.extend([("p-main", Role::Main), ("p-bash1", Role::Terminal)]);
        let mut c = ctx(&list);
        let leaf = |n: &str| json!({"cell": format!("c-{n}"), "machine": "", "agent": n, "at": 42, "auto_placed": true});
        let pair = |a, b| json!({"split": "right", "ratio": 700, "a": a, "b": b});
        let initial = json!({"tabs": [
            {"id":"main", "name":"main", "tree": leaf("p-main")},
            {"id":"one", "name":"workers 1", "tree": pair(leaf("d"), leaf("a"))},
            {"id":"two", "name":"workers 2", "tree": pair(leaf("f"), leaf("c"))},
            {"id":"three", "name":"workers 3", "tree": pair(leaf("e"), leaf("b"))},
            {"id":"pin", "name":"workers 9", "pinned": true, "tree": leaf("pinned")},
            {"id":"shell", "name":"workers 8", "tree": pair(leaf("p-bash1"), leaf("g"))}
        ]});
        let mut doc = Doc::parse(&initial, "seed");
        c.in_use.insert("c-d".into());
        let before = doc.to_json();
        assert!(doc.apply(&Op::AutoTidyWorkers, "auto", 1, &c).changed());
        let after = doc.to_json();
        for id in ["main", "one", "pin", "shell"] {
            let tab = |v: &Value| {
                v["tabs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|t| t["id"] == id)
                    .unwrap()
                    .clone()
            };
            assert_eq!(tab(&before), tab(&after), "changed protected tab {id}");
        }
        assert_eq!(
            tabs(&doc)[2],
            (
                "workers 2".into(),
                vec!["b".into(), "c".into(), "e".into(), "f".into()]
            )
        );
        assert!(
            !after["tabs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["id"] == "three")
        );
        c.in_use.clear();
        assert!(doc.apply(&Op::AutoTidyWorkers, "leave", 2, &c).changed());
        assert_eq!(
            tabs(&doc)[1],
            (
                "workers 1".into(),
                vec!["a".into(), "b".into(), "c".into(), "d".into()]
            )
        );
        for n in ["a", "b", "c", "d", "e", "f"] {
            let cell = doc.cell_of(n).unwrap();
            assert_eq!(
                doc.leaves[&cell],
                leaf(n),
                "lost the cell id or metadata for {n}"
            );
        }
        assert!(!doc.apply(&Op::AutoTidyWorkers, "again", 3, &c).changed());
    }

    #[test]
    fn manual_tree_edits_and_unmarked_layouts_wait_for_explicit_tidy() {
        let c = ctx(&workers(&["a", "b", "c", "d", "e"]));
        let mut doc = Doc::parse(&json!({}), "seed");
        place_all(&mut doc, &c);
        let before = doc.to_json();
        let mut app = plain(&before);
        assert!(
            diff(&before, &app).is_empty(),
            "owner metadata is not a person's edit"
        );
        app["tabs"][0]["tree"]["ratio"] = json!(700);
        apply_all(&mut doc, &diff(&before, &app), &c, 20);
        let edited = doc.to_json();
        doc = Doc::parse(&edited, "reload");
        assert!(!doc.apply(&Op::AutoTidyWorkers, "auto", 25, &c).changed());
        assert_eq!(doc.to_json(), edited, "the person's tree changed");
        assert!(doc.apply(&Op::TidyWorkers, "explicit", 26, &c).changed());

        let mut legacy = Doc::parse(&plain(&before), "legacy");
        let unmarked = legacy.to_json();
        assert!(!legacy.apply(&Op::AutoTidyWorkers, "auto", 27, &c).changed());
        assert_eq!(
            legacy.to_json(),
            unmarked,
            "unknown placement is not owner placement"
        );
        assert!(legacy.apply(&Op::TidyWorkers, "explicit", 28, &c).changed());
    }
    #[test]
    fn explicit_tidy_includes_viewed_tabs_and_wire_replay_is_identical() {
        let mut c = ctx(&workers(&["a", "b", "c", "d", "e"]));
        let leaf = |n: &str| json!({"cell": format!("c-{n}"), "machine":"", "agent":n, "auto_placed":true});
        let initial = json!({"tabs": [
            {"id":"one", "name":"workers 1", "tree":leaf("e")},
            {"id":"two", "name":"workers 2", "tree":{"split":"right", "a":leaf("d"), "b":leaf("c")}},
            {"id":"three", "name":"workers 3", "tree":{"split":"right", "a":leaf("b"), "b":leaf("a")}}
        ]});
        for n in ["a", "c", "e"] {
            c.in_use.insert(format!("c-{n}"));
        }
        let mut owner = Doc::parse(&initial, "seed");
        assert!(!owner.apply(&Op::AutoTidyWorkers, "auto", 1, &c).changed());
        let op = serde_json::from_value::<Op>(json!({"kind":"workers.tidy"})).unwrap();
        assert!(owner.apply(&op, "person", 2, &c).changed());
        assert_eq!(
            tabs(&owner),
            [
                (
                    "workers 1".into(),
                    vec!["a".into(), "b".into(), "c".into(), "d".into()]
                ),
                ("workers 2".into(), vec!["e".into()])
            ]
        );
        let mut replica = Doc::parse(&initial, "seed");
        replica.apply(&op, "person", 2, &c);
        assert_eq!(replica.to_json(), owner.to_json());
    }

    #[test]
    fn sessions_are_placed_by_role_four_workers_to_a_tab_and_the_document_round_trips() {
        let mut list = workers(&["w1", "w2", "w3", "w4", "w5"]);
        list.push(("p-bash1", Role::Terminal));
        list.push(("p-main", Role::Main));
        let c = ctx(&list);
        let mut doc = Doc::parse(&json!({}), "seed");
        place_all(&mut doc, &c);
        assert_eq!(
            tabs(&doc),
            [
                ("main".into(), vec!["p-bash1".into(), "p-main".into()]),
                (
                    "workers 1".into(),
                    vec!["w1".into(), "w2".into(), "w3".into(), "w4".into()]
                ),
                ("workers 2".into(), vec!["w5".into()]),
            ]
        );
        // Placing again changes nothing: an operation is idempotent.
        let before = doc.to_json();
        assert!(
            !doc.apply(&Op::Place { agent: "w1".into() }, "again", 99, &c)
                .changed()
        );
        assert_eq!(doc.to_json(), before);
        // The written document reads back the same, and ids survive.
        let again = Doc::parse(&before, "x");
        assert_eq!(again.to_json(), before);
        assert_eq!(before["agent_ids"]["w1"], "id-w1");
        // Two owners applying the same operations make the same document.
        let mut other = Doc::parse(&json!({}), "seed");
        place_all(&mut other, &c);
        assert_eq!(other.to_json(), before);
    }

    #[test]
    fn the_person_closes_a_cell_and_it_is_not_put_back_a_stopped_worker_is_released() {
        let mut c = ctx(&[
            ("p-main", Role::Main),
            ("w1", Role::Worker),
            ("w2", Role::Worker),
        ]);
        let mut doc = Doc::parse(&json!({}), "seed");
        place_all(&mut doc, &c);
        let w1 = cid(&doc, "w1");
        assert!(
            doc.apply(&Op::CellClose { cell: w1 }, "close", 10, &c)
                .changed()
        );
        assert!(doc.tabs.closed.contains("w1"));
        assert!(
            !doc.apply(&Op::Place { agent: "w1".into() }, "p", 11, &c)
                .changed()
        );
        // Shown again by the person: no longer closed.
        let w2 = cid(&doc, "w2");
        doc.apply(
            &Op::CellBeside {
                cell: w2,
                new: "n1".into(),
                shows: json!({"machine": "", "agent": "w1"}),
            },
            "show",
            12,
            &c,
        );
        assert!(doc.cell_of("w1").is_some() && !doc.tabs.closed.contains("w1"));
        // A stopped worker leaves; not while a person is in its cell; not the main.
        c.sessions[2].stopped = true;
        c.in_use.insert(cid(&doc, "w2"));
        assert!(
            !doc.apply(&Op::Release { agent: "w2".into() }, "r1", 13, &c)
                .changed()
        );
        c.in_use.clear();
        assert!(
            doc.apply(&Op::Release { agent: "w2".into() }, "r2", 14, &c)
                .changed()
        );
        assert!(doc.cell_of("w2").is_none() && !doc.tabs.placed.contains("w2"));
        c.sessions[0].stopped = true;
        assert!(
            !doc.apply(
                &Op::Release {
                    agent: "p-main".into()
                },
                "r3",
                15,
                &c
            )
            .changed()
        );
        // A stopped one is not placed; running again, it is.
        assert!(
            !doc.apply(&Op::Place { agent: "w2".into() }, "p2", 16, &c)
                .changed()
        );
        c.sessions[2].stopped = false;
        assert!(
            doc.apply(&Op::Place { agent: "w2".into() }, "p3", 17, &c)
                .changed()
        );
    }

    #[test]
    fn recording_an_already_lone_main_is_not_a_layout_move() {
        let c = ctx(&[("lead", Role::Main)]);
        let mut doc = Doc::parse(
            &json!({"tabs":[{"id":"tab","name":"main","tree":{"cell":"cell","agent":"lead","machine":""}}]}),
            "seed",
        );
        let before = doc.to_json()["tabs"].clone();
        assert!(matches!(
            doc.apply(&Op::ArrangeMain, "main", 1, &c),
            Outcome::Noop(_)
        ));
        assert_eq!(doc.to_json()["tabs"], before);
    }
    #[test]
    fn a_new_main_assignment_reopens_a_closed_session_once() {
        let mut c = ctx(&[("a", Role::Worker), ("b", Role::Worker)]);
        let mut doc = Doc::parse(&json!({}), "seed");
        place_all(&mut doc, &c);
        let cell = cid(&doc, "b");
        doc.apply(&Op::CellClose { cell }, "close", 10, &c);
        c.sessions[1].role = Role::Main;
        assert!(doc.apply(&Op::ArrangeMain, "main", 11, &c).changed());
        assert_eq!(tabs(&doc)[0], ("main".into(), vec!["b".into()]));
        let cell = cid(&doc, "b");
        doc.apply(&Op::CellClose { cell }, "close-again", 12, &c);
        assert!(!doc.apply(&Op::ArrangeMain, "main-again", 13, &c).changed());
        assert!(!doc.has_cell("b"));
    }
    #[test]
    fn a_main_set_later_goes_to_the_main_tab_once_and_workers_leave_it() {
        let mut c = ctx(&[
            ("lead", Role::Worker),
            ("w1", Role::Worker),
            ("p-bash1", Role::Terminal),
        ]);
        let mut doc = Doc::parse(&json!({}), "seed");
        place_all(&mut doc, &c);
        assert_eq!(tabs(&doc)[0].0, "main", "the terminal took the empty cell");
        c.sessions[0].role = Role::Main;
        assert!(doc.apply(&Op::ArrangeMain, "am", 20, &c).changed());
        assert_eq!(tabs(&doc)[0], ("main".into(), vec!["lead".into()]));
        assert!(
            tabs(&doc)
                .iter()
                .any(|(n, a)| n == "workers 1" && a == &vec!["w1".to_string()])
        );
        assert_eq!(doc.tabs.main.as_deref(), Some("id-lead"));
        assert!(
            !doc.apply(&Op::ArrangeMain, "am2", 21, &c).changed(),
            "once"
        );
    }

    #[test]
    fn a_place_request_makes_room_by_sending_the_oldest_worker_away_and_spares_the_cell_in_use() {
        let mut list = workers(&["w1", "w2", "w3", "w4", "w5"]);
        list.push(("p-main", Role::Main));
        let mut c = ctx(&list);
        let mut doc = Doc::parse(&json!({}), "seed");
        place_all(&mut doc, &c);
        // The main asks for three workers beside it: its tab holds four.
        for (i, w) in ["w1", "w2", "w3"].iter().enumerate() {
            let op = Op::PlaceRequest {
                by: "p-main".into(),
                who: (*w).into(),
                away: false,
            };
            assert_eq!(
                doc.apply(&op, &format!("pr{i}"), 30 + i as u64, &c),
                Outcome::Applied(format!("placed {w} beside p-main"))
            );
        }
        assert_eq!(tabs(&doc)[0].1.len(), 4);
        // A fourth: the oldest placed worker there (w1) leaves for a workers tab.
        let op = Op::PlaceRequest {
            by: "p-main".into(),
            who: "w4".into(),
            away: false,
        };
        assert!(doc.apply(&op, "pr4", 34, &c).changed());
        let main = &tabs(&doc)[0].1;
        assert!(
            main.contains(&"w4".to_string()) && !main.contains(&"w1".to_string()),
            "{:?}",
            tabs(&doc)
        );
        // A full workers tab cannot make room: a worker there is already in a workers tab.
        let op = Op::PlaceRequest {
            by: "w5".into(),
            who: "w2".into(),
            away: false,
        };
        assert!(doc.apply(&op, "pr5", 35, &c).changed(), "w5's tab has room");
        // Away: to a workers tab; the cell a person is using is refused.
        c.in_use.insert(cid(&doc, "w4"));
        let away = Op::PlaceRequest {
            by: "p-main".into(),
            who: "w4".into(),
            away: true,
        };
        assert!(matches!(
            doc.apply(&away, "pa", 36, &c),
            Outcome::Refused(_)
        ));
        c.in_use.clear();
        assert!(doc.apply(&away, "pb", 37, &c).changed());
        assert!(!tabs(&doc)[0].1.contains(&"w4".to_string()));
    }

    #[test]
    fn an_agents_place_request_does_not_bring_back_a_session_the_person_closed() {
        let c = ctx(&[("p-main", Role::Main), ("w1", Role::Worker)]);
        let mut doc = Doc::parse(&json!({}), "seed");
        place_all(&mut doc, &c);
        let w1 = cid(&doc, "w1");
        doc.apply(&Op::CellClose { cell: w1 }, "close", 10, &c);
        let ask = Op::PlaceRequest {
            by: "p-main".into(),
            who: "w1".into(),
            away: false,
        };
        assert_eq!(
            doc.apply(&ask, "ask", 11, &c),
            Outcome::Refused("w1 stays closed (closed by you)".into())
        );
        assert!(doc.cell_of("w1").is_none());
    }
    #[test]
    fn person_operations_on_tabs_and_cells_and_what_happens_when_the_target_is_gone() {
        let c = ctx(&[("p-main", Role::Main), ("w1", Role::Worker)]);
        let mut doc = Doc::parse(&json!({}), "seed");
        place_all(&mut doc, &c);
        let main = doc.tabs.list[0].id.clone();
        let wt = doc.tabs.list[1].id.clone();
        assert!(
            doc.apply(
                &Op::TabRename {
                    tab: wt.clone(),
                    name: "review".into()
                },
                "a",
                40,
                &c
            )
            .changed()
        );
        assert!(
            doc.apply(
                &Op::TabMove {
                    tab: wt.clone(),
                    after: None
                },
                "b",
                41,
                &c
            )
            .changed()
        );
        assert_eq!(doc.tabs.list[0].name, "review");
        assert!(
            doc.apply(
                &Op::TabPin {
                    tab: main.clone(),
                    pinned: true
                },
                "c",
                42,
                &c
            )
            .changed()
        );
        let m = cid(&doc, "p-main");
        assert!(
            doc.apply(
                &Op::CellSplit {
                    cell: m.clone(),
                    down: true,
                    new: "s1".into(),
                    shows: None
                },
                "d",
                43,
                &c
            )
            .changed()
        );
        assert!(doc.cell("s1").is_some());
        assert!(
            doc.apply(
                &Op::CellMove {
                    cell: "s1".into(),
                    to_tab: wt.clone()
                },
                "e",
                44,
                &c
            )
            .changed()
        );
        // A cell closed meanwhile: showing in it opens a tab instead; renaming a gone tab is refused.
        let shown = Op::CellShow {
            cell: "gone".into(),
            shows: json!({"machine": "", "agent": "w1"}),
        };
        assert!(matches!(
            doc.apply(&shown, "f", 45, &c),
            Outcome::Retargeted(_)
        ));
        assert_eq!(
            doc.tabs
                .cells()
                .iter()
                .filter(|n| doc.agent(**n) == Some("w1"))
                .count(),
            1,
            "one cell per session"
        );
        assert!(matches!(
            doc.apply(
                &Op::TabRename {
                    tab: "gone".into(),
                    name: "x".into()
                },
                "g",
                46,
                &c
            ),
            Outcome::Refused(_)
        ));
        // Closing a tab closes its sessions; the last tab stays.
        assert!(doc.apply(&Op::TabClose { tab: wt }, "h", 47, &c).changed());
        let ids: Vec<String> = doc.tabs.list.iter().map(|t| t.id.clone()).collect();
        for t in &ids[1..] {
            doc.apply(&Op::TabClose { tab: t.clone() }, "i", 48, &c);
        }
        assert!(matches!(
            doc.apply(
                &Op::TabClose {
                    tab: ids[0].clone()
                },
                "j",
                49,
                &c
            ),
            Outcome::Refused(_)
        ));
    }

    /// The document without what only the owner adds (each cell's placing order).
    fn plain(v: &Value) -> Value {
        let mut v = v.clone();
        fn strip(n: &mut Value) {
            if n.get("split").is_some() {
                strip(&mut n["a"]);
                strip(&mut n["b"]);
            } else if let Some(o) = n.as_object_mut() {
                o.remove("at");
                o.remove("auto_placed");
            }
        }
        for t in v["tabs"].as_array_mut().into_iter().flatten() {
            strip(&mut t["tree"]);
        }
        v
    }
    fn apply_all(doc: &mut Doc, ops: &[Value], c: &Ctx, from: u64) {
        for (i, o) in ops.iter().enumerate() {
            let op: Op = serde_json::from_value(o.clone()).unwrap();
            assert!(
                !matches!(
                    doc.apply(&op, &format!("d{i}"), from + i as u64, c),
                    Outcome::Refused(_)
                ),
                "{o}"
            );
        }
    }
    #[test]
    fn the_operations_an_app_sends_make_the_owners_document_its_own() {
        let mut list = workers(&["w1", "w2", "w3", "w4", "w5"]);
        list.push(("p-main", Role::Main));
        let c = ctx(&list);
        let mut owner = Doc::parse(&json!({}), "seed");
        place_all(&mut owner, &c);
        let before = owner.to_json();
        // The app (its own document has no placing order): renames and pins workers 1, moves it
        // first, closes workers 2, opens a tab with w5 and a document, closes w2's cell.
        let mut after = plain(&before);
        let tabs = after["tabs"].as_array_mut().unwrap();
        let w1 = tabs.iter().position(|t| t["name"] == "workers 1").unwrap();
        tabs[w1]["name"] = json!("review");
        tabs[w1]["pinned"] = json!(true);
        let moved = tabs.remove(w1);
        tabs.insert(0, moved);
        tabs.retain(|t| t["name"] != "workers 2");
        tabs.push(json!({"id": "t-new", "name": "notes", "pinned": false, "tree": {"split": "right", "ratio": 500,
            "a": {"cell": "c-w5", "machine": "", "agent": "w5"}, "b": {"cell": "c-doc", "doc": {"machine": "", "id": "d1"}}}}));
        let review = &mut tabs[0]["tree"];
        fn drop_w2(n: &mut Value) -> bool {
            if n.get("split").is_some() {
                if drop_w2(&mut n["a"]) {
                    *n = n["b"].clone();
                } else if drop_w2(&mut n["b"]) {
                    *n = n["a"].clone();
                }
                false
            } else {
                n["agent"] == "w2"
            }
        }
        drop_w2(review);
        after["closed"] = json!(["w2"]);
        after["placed"] = json!(["p-main", "w1", "w3", "w4", "w5"]);
        let ops = diff(&before, &after);
        let kinds: Vec<&str> = ops.iter().map(|o| o["kind"].as_str().unwrap()).collect();
        assert!(
            kinds.contains(&"tab.close")
                && kinds.contains(&"tab.rename")
                && kinds.contains(&"tab.pin"),
            "{kinds:?}"
        );
        assert!(
            kinds.contains(&"tab.move") && kinds.contains(&"marks") && kinds.contains(&"tab.set"),
            "{kinds:?}"
        );
        apply_all(&mut owner, &ops, &c, 100);
        let made = plain(&owner.to_json());
        assert_eq!(made["tabs"], after["tabs"], "{made}");
        assert_eq!(made["closed"], json!(["w2"]));
        // Nothing changed: nothing to send.
        assert!(diff(&owner.to_json(), &made).is_empty());
    }
    #[test]
    fn a_tab_opened_and_the_old_one_closed_before_one_send_leave_only_the_new_one() {
        // J-B04 on a slow computer: the new tab and the close of the only other went in one send.
        let c = ctx(&[
            ("w-a", Role::Worker),
            ("w-b", Role::Worker),
            ("p-bash1", Role::Terminal),
        ]);
        let mut owner = Doc::parse(&json!({}), "seed");
        apply_all(
            &mut owner,
            &[
                json!({"kind": "auto.place", "args": {"agent": "w-a"}}),
                json!({"kind": "auto.place", "args": {"agent": "w-b"}}),
            ],
            &c,
            1,
        );
        let before = plain(&owner.to_json());
        assert_eq!(before["tabs"].as_array().unwrap().len(), 1);
        let after = json!({"tabs": [{"id": "t-new", "name": "tab 1", "pinned": false,
            "tree": {"cell": "c-sh", "machine": "", "agent": "p-bash1"}}],
            "placed": ["p-bash1"], "closed": ["w-a", "w-b"]});
        apply_all(&mut owner, &diff(&before, &after), &c, 10);
        let end = plain(&owner.to_json());
        let names: Vec<&str> = end["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["tab 1"], "{end}");
    }
    #[test]
    fn a_shell_a_run_left_and_a_numbered_one_are_terminals() {
        assert!(is_terminal_name("p", "p-bash-3fa2c1") && is_terminal_name("p", "p-bash2"));
        assert!(
            !is_terminal_name("p", "p-bash-")
                && !is_terminal_name("p", "p-bash-3fa2c1x")
                && !is_terminal_name("p", "p-w1")
        );
    }
    #[test]
    fn two_apps_rename_one_tab_and_reorder_both_end_with_the_later_and_neither_undoes_the_other() {
        let c = ctx(&[("p-main", Role::Main), ("w1", Role::Worker)]);
        let mut owner = Doc::parse(&json!({}), "seed");
        place_all(&mut owner, &c);
        let base = plain(&owner.to_json());
        // App A renames workers 1; app B, from the same document, moves it first and renames it.
        let mut a = base.clone();
        a["tabs"][1]["name"] = json!("from-a");
        let mut b = base.clone();
        b["tabs"][1]["name"] = json!("from-b");
        let t = b["tabs"].as_array_mut().unwrap().remove(1);
        b["tabs"].as_array_mut().unwrap().insert(0, t);
        apply_all(&mut owner, &diff(&base, &a), &c, 10);
        apply_all(&mut owner, &diff(&base, &b), &c, 20);
        let end = plain(&owner.to_json());
        assert_eq!(
            end["tabs"][0]["name"], "from-b",
            "the later name, and B's order"
        );
        // A's rename did not bring back the old order, and B did not touch what A did not change.
        assert_eq!(end["tabs"].as_array().unwrap().len(), 2);
    }
    #[test]
    fn operations_read_from_their_wire_form() {
        let op: Op = serde_json::from_value(
            json!({"kind": "tab.rename", "args": {"tab": "t", "name": "n"}}),
        )
        .unwrap();
        assert_eq!(
            op,
            Op::TabRename {
                tab: "t".into(),
                name: "n".into()
            }
        );
        let op: Op = serde_json::from_value(json!({"kind": "auto.drop_empty_workers"})).unwrap();
        assert_eq!(op, Op::DropEmptyWorkers);
        assert!(serde_json::from_value::<Op>(json!({"kind": "tab.explode", "args": {}})).is_err());
    }

    #[test]
    fn the_tab_made_for_an_agents_document_takes_the_next_ones_name() {
        let c = ctx(&[("p-main", Role::Main)]);
        let mut doc = Doc::parse(&json!({}), "seed");
        place_all(&mut doc, &c);
        let open = |id: &str, name: &str| Op::OpenDoc {
            by: "p-main".into(),
            shows: json!({"doc": {"machine": "", "id": id}}),
            tab: true,
            name: name.into(),
        };
        assert!(doc.apply(&open("d1", "First"), "a", 10, &c).changed());
        assert!(tabs(&doc).iter().any(|(n, _)| n == "First"));
        assert!(doc.apply(&open("d2", "Second"), "b", 11, &c).changed());
        let names: Vec<String> = tabs(&doc).into_iter().map(|(n, _)| n).collect();
        assert!(
            names.contains(&"Second".to_string()) && !names.contains(&"First".to_string()),
            "{names:?}"
        );
    }
    #[test]
    fn a_cell_open_as_a_reader_becomes_a_card_when_its_kind_says_page_and_not_the_other_way_by_accident()
     {
        let c = ctx(&[("p-main", Role::Main), ("w1", Role::Worker)]);
        let mut doc = Doc::parse(&json!({}), "seed");
        place_all(&mut doc, &c);
        let open = |form: &str| Op::OpenDoc {
            by: "w1".into(),
            shows: json!({form: {"machine": "", "id": "d1"}}),
            tab: false,
            name: "Plan".into(),
        };
        let reform = |form: &str| Op::ReformDoc {
            shows: json!({form: {"machine": "", "id": "d1"}}),
            name: "Plan".into(),
        };
        let forms = |doc: &Doc| -> Vec<&'static str> {
            doc.leaves
                .values()
                .filter_map(|l| ["doc", "card"].into_iter().find(|k| l[*k]["id"] == "d1"))
                .collect()
        };
        assert!(doc.apply(&open("doc"), "a", 10, &c).changed());
        assert_eq!(forms(&doc), ["doc"]);
        let cells = doc.tabs.cells().len();
        // Its record is a page now: the owner reforms the cell, in place.
        let cell = doc
            .leaves
            .iter()
            .find(|(_, l)| l["doc"]["id"] == "d1")
            .map(|(n, _)| doc.cid(*n).to_string())
            .unwrap();
        assert_eq!(
            doc.apply(&reform("card"), "b", 11, &c),
            Outcome::Applied(format!("Plan in {cell} is a page card now"))
        );
        assert_eq!(forms(&doc), ["card"]);
        assert_eq!(doc.tabs.cells().len(), cells, "no new cell");
        // Already so: nothing to do, and the same form shown again moves nothing.
        assert!(matches!(
            doc.apply(&reform("card"), "c", 12, &c),
            Outcome::Noop(_)
        ));
        assert!(matches!(
            doc.apply(&open("card"), "d", 13, &c),
            Outcome::Noop(_)
        ));
        // Shown again with the form changed back (a page that is text now): the open cell is refreshed.
        assert!(doc.apply(&open("doc"), "e", 14, &c).changed());
        assert_eq!(forms(&doc), ["doc"]);
        assert_eq!(
            doc.tabs.cells().len(),
            cells,
            "refreshed, not a second cell"
        );
        // A document that is not open anywhere is not reformed into existence.
        let other = Op::ReformDoc {
            shows: json!({"card": {"machine": "", "id": "nowhere"}}),
            name: "x".into(),
        };
        assert!(matches!(doc.apply(&other, "f", 15, &c), Outcome::Noop(_)));
    }
    #[test]
    fn an_open_document_goes_beside_its_agent_or_into_a_tab_and_empty_workers_tabs_go() {
        let c = ctx(&[("p-main", Role::Main), ("w1", Role::Worker)]);
        let mut doc = Doc::parse(&json!({}), "seed");
        place_all(&mut doc, &c);
        let open = |id: &str, card: bool, tab: bool, name: &str| Op::OpenDoc {
            by: "w1".into(),
            shows: json!({(if card { "card" } else { "doc" }): {"machine": "", "id": id}}),
            tab,
            name: name.into(),
        };
        let shown = |doc: &Doc, id: &str| {
            doc.leaves
                .values()
                .any(|l| ["doc", "card"].iter().any(|k| l[*k]["id"] == id))
        };
        assert_eq!(
            doc.apply(&open("d1", false, false, "Notes"), "o1", 50, &c),
            Outcome::Applied("w1 opened Notes beside it".into())
        );
        // The same document again: it is open already, nothing moves.
        assert!(matches!(
            doc.apply(&open("d1", false, false, "Notes"), "o1b", 50, &c),
            Outcome::Noop(_)
        ));
        // The next one, beside or in a tab, takes the project's one agent document cell.
        let cells = doc.tabs.cells().len();
        assert_eq!(
            doc.apply(&open("d2", true, false, "Page"), "o1c", 50, &c),
            Outcome::Applied("w1 opened Page in the document cell".into())
        );
        assert_eq!(
            doc.apply(&open("d3", false, true, "Third"), "o1d", 50, &c),
            Outcome::Applied("w1 opened Third in the document cell".into())
        );
        assert_eq!(doc.tabs.cells().len(), cells);
        assert!(!shown(&doc, "d1") && !shown(&doc, "d2") && shown(&doc, "d3"));
        // A person in that cell keeps it: the next document gets a cell of its own, which is the
        // agent document cell from then on.
        let (agents, _) = doc.agent_doc().expect("the agent document cell");
        let mut busy = c.clone();
        busy.in_use.insert(doc.cid(agents).to_string());
        assert!(
            doc.apply(&open("d4", false, false, "Four"), "o1e", 50, &busy)
                .changed()
        );
        assert_eq!(doc.tabs.cells().len(), cells + 1);
        assert!(shown(&doc, "d3"), "the person's cell is untouched");
        assert_ne!(doc.agent_doc().unwrap().0, agents);
        // Read and left: it closes; with the person in it, or once the person put something else
        // there, it is not the agents' to close.
        let (now, _) = doc.agent_doc().unwrap();
        let cid = doc.cid(now).to_string();
        let close = Op::CloseDoc {
            cell: cid.clone(),
            name: "Four".into(),
        };
        let mut there = c.clone();
        there.in_use.insert(cid.clone());
        assert!(matches!(
            doc.apply(&close, "x1", 51, &there),
            Outcome::Noop(_)
        ));
        assert!(doc.apply(&close, "x2", 51, &c).changed());
        assert!(!shown(&doc, "d4") && doc.agent_doc().is_none());
        assert!(
            doc.apply(&open("d5", false, false, "Five"), "o3", 52, &c)
                .changed()
        );
        let (five, _) = doc.agent_doc().unwrap();
        let person = Op::CellShow {
            cell: doc.cid(five).to_string(),
            shows: json!({"doc": {"machine": "", "id": "mine"}}),
        };
        assert!(doc.apply(&person, "p1", 53, &c).changed());
        assert!(
            doc.agent_doc().is_none(),
            "a cell the person filled is not the agents'"
        );
        let close = Op::CloseDoc {
            cell: doc.cid(five).to_string(),
            name: "Five".into(),
        };
        assert!(matches!(doc.apply(&close, "x3", 54, &c), Outcome::Noop(_)));
        // w1 gone: its cell leaves; the document cells keep workers 1; an emptied workers tab goes.
        assert!(
            doc.apply(&Op::Prune { agent: "w1".into() }, "pr", 55, &c)
                .changed()
        );
        let empty = doc.next;
        doc.tabs.insert_tab(doc.tabs.list.len(), "workers 7", empty);
        doc.leaves.insert(empty, json!({"cell": "e"}));
        doc.next += 1;
        assert!(doc.apply(&Op::DropEmptyWorkers, "dw", 56, &c).changed());
        assert!(!tabs(&doc).iter().any(|(n, _)| n == "workers 7"));
    }
}
