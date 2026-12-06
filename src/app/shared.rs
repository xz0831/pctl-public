//! The arrangement of a project is shared: it lives in the state of the computer whose registry holds
//! the project (`Core::layout_get` / `layout_put`, over the bridge for another computer), and every app
//! that shows the project keeps its tabs equal to it. What stays with the device is the tab on screen,
//! the keyboard focus, the sidebar folding and the reading places (`app-view.json`).
//!
//! An app changes its tabs at once and publishes them at most once a second. To an owner that takes
//! layout operations (`layout_ops` in its hello) it sends what changed since the document it last
//! had, as operations the owner applies in arrival order (a tab's name, pin, place and cells each
//! on their own, so one device's change does not undo another's); to an older owner, the whole
//! document with the sequence it last saw (a compare-and-swap). A change another app made shows up
//! as a newer sequence in the `list` answer (at once after a `layout` event) and is fetched and
//! applied without moving this app's tab or focus. When another device's later change replaced one
//! of this app's (the owner's log says so), the status line says what won.
use super::{App, Id, machines::Mach};
use crate::Core;
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::mpsc,
    time::{Duration, Instant},
};

/// Publish a changed arrangement no more often than this.
const PUBLISH_EVERY: Duration = Duration::from_secs(1);
/// Wait this long after a failure (a computer down, an old pctl without the ops) before asking again.
const RETRY: Duration = Duration::from_secs(3);
const OLD_PCTL: Duration = Duration::from_secs(60);
/// A request to another computer is given this long.
const WITHIN: Duration = Duration::from_secs(8);

pub(super) enum Wait {
    Get,
    /// A write in flight, with the document it carries.
    Put(Value),
    /// Operations in flight, with the document they make.
    Ops(Value),
}

/// What this app knows about the owner's document of one project.
pub struct Shared {
    /// The sequence last seen on the owner (0: none yet), and our text of that document.
    seq: u64,
    text: String,
    /// That document itself: what the next change is merged against.
    base: Value,
    /// The owner has been asked at least once, so a document that is there has been taken.
    known: bool,
    wait: Option<(Wait, mpsc::Receiver<Result<Value>>)>,
    /// The owner's log since `seq`, asked with a fetch: whose change replaced one of this app's.
    since: Option<mpsc::Receiver<Result<Value>>>,
    /// The sequence this app's unsent changes were made on, kept across a fetch: the owner tells
    /// from it whether they replace a change the person had not seen.
    ops_base: Option<u64>,
    /// One explicit tidy, kept with the same operation id until the owner answers it.
    tidy: Option<String>,
    put_at: Instant,
    retry_at: Instant,
}
impl Shared {
    /// A project whose document this app has taken (or published): `doc` at sequence `seq`.
    #[cfg(test)]
    pub(super) fn at(seq: u64, doc: &Value) -> Self {
        Self {
            seq,
            text: doc.to_string(),
            base: doc.clone(),
            known: true,
            ..Self::default()
        }
    }
}
impl Default for Shared {
    fn default() -> Self {
        Self {
            seq: 0,
            text: String::new(),
            base: Value::Null,
            known: false,
            wait: None,
            since: None,
            ops_base: None,
            tidy: None,
            put_at: Instant::now() - PUBLISH_EVERY,
            retry_at: Instant::now(),
        }
    }
}

/// What a cell of the shared document refers to by computer.
#[derive(Clone, Copy)]
enum Ref {
    Agent,
    Doc,
    Gallery,
    Card,
}

/// Call `f` on every leaf of a layout tree.
/// How the status line names an older app's device (`old:<ssh client address>`).
fn older(device: &str) -> String {
    match device.trim_start_matches("old:") {
        "" => "a device".into(),
        at => at.into(),
    }
}
fn each_leaf(n: &mut Value, f: &mut dyn FnMut(&mut Value)) {
    if n.get("split").is_some() {
        each_leaf(&mut n["a"], f);
        each_leaf(&mut n["b"], f);
    } else {
        f(n);
    }
}

impl App {
    pub(super) fn tidy_workers(&mut self, core: &Core, p: &Id) {
        if !self.takes_ops(p) {
            self.say("Layout operations are unavailable on that computer");
            return;
        }
        self.shared.entry(p.clone()).or_default().tidy = Some(crate::id());
        self.say("Tidying workers…");
        self.sync_layouts(core);
        self.poke_machine(&p.machine);
    }
    /// The shared document names computers the same way for every viewer: "" is the one that holds
    /// the project, any other is its install id (`Core::machine_id`; its host name for an older pctl
    /// without one, and in documents written before ids). A viewer's own ids ("" for itself, its saved label
    /// for another computer) differ from one app to the next. Where `f` is given a machine id, the
    /// name of what the cell shows and what kind of thing that is, it returns the id to put there.
    fn rename_machines(&self, doc: &mut Value, f: &dyn Fn(&str, &str, Ref) -> String) {
        for t in doc["tabs"].as_array_mut().into_iter().flatten() {
            each_leaf(&mut t["tree"], &mut |leaf| {
                let fields = [
                    (None, "agent", Ref::Agent),
                    (Some("doc"), "id", Ref::Doc),
                    (Some("gallery"), "project", Ref::Gallery),
                    (Some("card"), "id", Ref::Card),
                ];
                for (inner, key, kind) in fields {
                    let holder = match inner {
                        Some(i) => leaf.get_mut(i),
                        None => Some(&mut *leaf),
                    };
                    let Some(holder) = holder else {
                        continue;
                    };
                    if let Some(name) = holder[key].as_str().map(String::from) {
                        let machine = holder["machine"].as_str().unwrap_or_default();
                        holder["machine"] = json!(f(machine, &name, kind));
                    }
                }
            });
        }
    }
    /// This app's tabs as the shared document of `p` has them.
    pub(super) fn to_shared(&self, p: &Id, mut doc: Value) -> Value {
        self.rename_machines(&mut doc, &|machine, _, _| {
            if machine == p.machine {
                return String::new();
            }
            let named = match self.mach(machine) {
                Some(m) => m.install_id().or_else(|| m.host()),
                None => None,
            };
            // A computer that has not said hello yet keeps this app's label for it: other apps
            // that have the same label still read it right.
            named.unwrap_or_else(|| machine.to_string())
        });
        doc
    }
    /// The shared document of `p` as this app's ids read it: an install id, else a host name (a
    /// document from before ids, or a computer whose pctl has none; two computers with one host
    /// name are told apart only by their ids). A document written by an older app
    /// holds that app's own ids; they are read as a label of a computer this app has, else as a
    /// cell of the computer that holds the project when it has something of that name (the one
    /// case it can be wrong in: a computer this app does not have, whose agent has the same name
    /// as one of the owner's).
    pub(super) fn read_shared(&self, p: &Id, mut doc: Value) -> Value {
        self.rename_machines(&mut doc, &|shared, name, kind| {
            if shared.is_empty() {
                return p.machine.clone();
            }
            let id = |m: &Mach| m.install_id().as_deref() == Some(shared);
            let host = |m: &Mach| m.host().as_deref() == Some(shared);
            if let Some(m) = self
                .machines
                .iter()
                .find(|m| id(m))
                .or_else(|| self.machines.iter().find(|m| host(m)))
            {
                return m.id.clone();
            }
            if shared == p.machine || self.mach(shared).is_some() {
                return shared.to_string();
            }
            let owner_has = match kind {
                Ref::Agent => self
                    .agents
                    .iter()
                    .any(|a| a.machine == p.machine && a.name == name),
                Ref::Doc | Ref::Card => self
                    .docs
                    .iter()
                    .chain(&self.done_docs)
                    .any(|d| d.machine == p.machine && d.id == name),
                Ref::Gallery => true,
            };
            if owner_has {
                p.machine.clone()
            } else {
                shared.to_string()
            }
        });
        doc
    }
    fn layout_text(&self, p: &Id) -> String {
        self.layout_doc(p)
            .map(|d| d.to_string())
            .unwrap_or_default()
    }
    /// Ask the owner of `p` (here, or over the bridge): the answer comes on the channel.
    fn layout_ask(&self, core: &Core, p: &Id, op: Value) -> Option<mpsc::Receiver<Result<Value>>> {
        if p.machine.is_empty() {
            let (tx, rx) = mpsc::channel();
            let name = p.name.as_str();
            let answer = match op["op"].as_str() {
                Some("layout_get") => core.layout_get(name, op["have"].as_u64().unwrap_or(0)),
                Some("layout_since") => core.layout_since(name, op["have"].as_u64().unwrap_or(0)),
                Some("layout_ops") => core.layout_apply(
                    name,
                    op["ops"].as_array().map_or(&[][..], Vec::as_slice),
                    false,
                ),
                _ => core.layout_put(name, op["base"].as_u64().unwrap_or(0), &op["doc"], "old:"),
            };
            let _ = tx.send(answer);
            return Some(rx);
        }
        let m = self.mach(&p.machine)?;
        if m.unusable().is_some() {
            return None;
        }
        m.request(op, Some(WITHIN)).ok()
    }
    /// Keep every project's tabs equal to the owner's document: fetch what others changed, publish
    /// what this app changed. Whether the screen changed.
    pub(super) fn sync_layouts(&mut self, core: &Core) -> bool {
        let mut dirty = false;
        let projects: Vec<Id> = self
            .tabs
            .iter()
            .filter(|(p, t)| t.settled && p.name != crate::memory::PROJECT)
            .map(|(p, _)| p.clone())
            .collect();
        for p in projects {
            if let Some(until) = self.layout_off.get(&p.machine)
                && Instant::now() < *until
            {
                continue;
            }
            let mut sh = self.shared.remove(&p).unwrap_or_default();
            dirty |= self.sync_layout(core, &p, &mut sh);
            self.shared.insert(p, sh);
        }
        dirty
    }
    /// The sequence of the owner's document of `p` this app has (0: none yet).
    pub(super) fn layout_seq(&self, p: &Id) -> u64 {
        self.shared.get(p).map_or(0, |sh| sh.seq)
    }
    /// A change of `p` the person made on what they saw at sequence `seen` (a box opened then): the
    /// operations that carry it say so, though the app took newer documents meanwhile.
    pub(super) fn edited_on(&mut self, p: &Id, seen: u64) {
        if let Some(sh) = self.shared.get_mut(p).filter(|_| seen > 0) {
            sh.ops_base = Some(sh.ops_base.map_or(seen, |b| b.min(seen)));
        }
    }
    /// The base the next operations of `p` go with.
    #[cfg(test)]
    pub(super) fn ops_base(&self, p: &Id) -> Option<u64> {
        self.shared.get(p).map(|sh| sh.ops_base.unwrap_or(sh.seq))
    }
    /// This app as the owner's log names it: its computer's install id and its own id.
    pub(super) fn device(&self) -> String {
        let install = self.machines[0].install.clone().unwrap_or_default();
        format!("{install}/{}", self.app_id)
    }
    /// Whether the computer that holds `p` arranges its layout itself (`Core::layout_auto`):
    /// this one, and one whose pctl says `layout_auto`, once the project has a shared document.
    /// Before that the app places the sessions itself, at once, and that is the first document.
    /// Not this app's own Memory view.
    pub(super) fn owner_places(&self, p: &Id) -> bool {
        p.name != crate::memory::PROJECT && self.layout_seq(p) > 0 && self.arranges(&p.machine)
    }
    /// Whether the computer arranges its projects' layouts itself (`layouts::Arranger`).
    pub(super) fn arranges(&self, machine: &str) -> bool {
        if machine.is_empty() {
            self.arranges_here
        } else {
            self.mach(machine).is_some_and(|m| m.can("layout_auto"))
        }
    }
    /// Whether the computer that holds `p` takes layout operations.
    fn takes_ops(&self, p: &Id) -> bool {
        p.machine.is_empty() || self.mach(&p.machine).is_some_and(|m| m.can("layout_ops"))
    }
    /// The status line for a change of another device that replaced one of this app's, from the
    /// owner's log: a tab renamed, moved, pinned or closed. Cells are not told: until the owner
    /// places sessions itself, every app's own placing would make them noise.
    pub(super) fn say_overridden(&mut self, ops: &[Value]) {
        let me = self.device();
        // An older app on the project, once: its changes come as whole tabs until the date.
        if let Some(d) = ops
            .iter()
            .filter_map(|o| o["device"].as_str())
            .find(|d| d.starts_with("old:") && !self.older_seen.contains(*d))
        {
            self.older_seen.insert(d.to_string());
            let who = older(d);
            self.say(format!(
                "{}{}: older pctl, read-only {}",
                who[..1].to_uppercase(),
                &who[1..],
                crate::layouts::OLD_CLIENTS_DATE
            ));
        }
        let lost = ops.iter().rev().find(|o| {
            o["result"]["overrode"]["device"] == me.as_str()
                && o["device"] != me.as_str()
                && matches!(
                    o["kind"].as_str(),
                    Some("tab.rename" | "tab.move" | "tab.pin" | "tab.close")
                )
        });
        // What the computer that holds the project arranged itself and tells the person: a worker
        // placed as an agent asked (or why not), the main's tab, a document opened or closed.
        let owner = ops.iter().rev().find(|o| {
            o["actor"] == "auto"
                && (o["kind"] == "auto.place_request"
                    || (matches!(
                        o["kind"].as_str(),
                        Some("auto.arrange_main" | "auto.open_doc" | "auto.close_doc")
                    ) && o["result"]["outcome"] == "applied"))
        });
        if let Some(o) = owner {
            let say = o["result"]["say"].as_str().unwrap_or_default();
            let a = &o["args"];
            // Short: beside the label it has about 40 columns of an 80-column window.
            let who = a["who"].as_str().unwrap_or("?");
            self.say(
                if o["result"]["outcome"] == "refused" && !say.starts_with(who) {
                    format!("{who} not moved: {say}")
                } else {
                    say.to_string()
                },
            );
        }
        let Some(o) = lost else { return };
        let device = o["device"].as_str().unwrap_or_default();
        let install = device.split('/').next().unwrap_or_default();
        // An older pctl has no install id: two such computers are not "here".
        let who = if device.starts_with("old:") {
            older(device)
        } else if !install.is_empty() && install == me.split('/').next().unwrap_or_default() {
            "another app here".to_string()
        } else {
            self.machines
                .iter()
                .find(|m| m.install_id().as_deref() == Some(install))
                .map_or_else(|| "another device".to_string(), |m| m.label.clone())
        };
        let a = &o["args"];
        let what = match o["kind"].as_str() {
            Some("tab.rename") => format!("Tab renamed to {}", a["name"].as_str().unwrap_or("?")),
            Some("tab.move") => "Tabs reordered".into(),
            Some("tab.pin") if a["pinned"] == true => "Tab pinned".into(),
            Some("tab.pin") => "Tab unpinned".into(),
            _ => "Tab closed".into(),
        };
        self.say(format!("{what} on {who}"));
    }
    fn sync_layout(&mut self, core: &Core, p: &Id, sh: &mut Shared) -> bool {
        let mut dirty = false;
        if let Some(rx) = sh.since.take() {
            match rx.try_recv() {
                Ok(Ok(v)) => {
                    let ops = v["ops"].as_array().cloned().unwrap_or_default();
                    self.say_overridden(&ops);
                }
                Err(mpsc::TryRecvError::Empty) => sh.since = Some(rx),
                _ => {}
            }
        }
        if let Some((what, rx)) = sh.wait.take() {
            match rx.try_recv() {
                Ok(answer) => dirty |= self.layout_answer(p, sh, what, answer),
                Err(mpsc::TryRecvError::Empty) => {
                    sh.wait = Some((what, rx));
                    return false;
                }
                Err(mpsc::TryRecvError::Disconnected) => sh.retry_at = Instant::now() + RETRY,
            }
        }
        if Instant::now() < sh.retry_at {
            return dirty;
        }
        let newer = self.layout_seen.get(p).is_some_and(|s| *s > sh.seq);
        if !sh.known || newer {
            // After this app's own operations too: the log says whether a later one replaced them.
            if sh.seq > 0 && self.takes_ops(p) {
                let op = json!({"op": "layout_since", "project": p.name, "have": sh.seq});
                sh.since = self.layout_ask(core, p, op);
            }
            let op = json!({"op": "layout_get", "project": p.name, "have": sh.seq});
            match self.layout_ask(core, p, op) {
                Some(rx) => sh.wait = Some((Wait::Get, rx)),
                None => sh.retry_at = Instant::now() + RETRY,
            }
            return dirty;
        }
        let text = self.layout_text(p);
        if (text != sh.text || sh.tidy.is_some())
            && (sh.tidy.is_some() || sh.put_at.elapsed() >= PUBLISH_EVERY)
        {
            let Some(doc) = self.layout_doc(p) else {
                return dirty;
            };
            sh.put_at = Instant::now();
            // Nothing shared yet: the first document is written whole, as before.
            if sh.seq > 0 && self.takes_ops(p) {
                let device = self.device();
                let mut ops: Vec<Value> = super::ops::diff(&sh.base, &doc)
                    .into_iter()
                    .map(|mut o| {
                        o["id"] = json!(crate::id());
                        o["actor"] = json!("person");
                        o["device"] = json!(device);
                        o["base"] = json!(sh.ops_base.unwrap_or(sh.seq));
                        o
                    })
                    .collect();
                if let Some(id) = &sh.tidy {
                    ops.push(json!({"id": id, "kind": "workers.tidy", "actor": "person",
                        "device": self.device(), "base": sh.ops_base.unwrap_or(sh.seq)}));
                }
                if ops.is_empty() {
                    // Only what the owner adds or a device keeps differs.
                    sh.text = text;
                    return dirty;
                }
                sh.ops_base = None;
                let op = json!({"op": "layout_ops", "project": p.name, "ops": ops});
                match self.layout_ask(core, p, op) {
                    Some(rx) => sh.wait = Some((Wait::Ops(doc), rx)),
                    None => sh.retry_at = Instant::now() + RETRY,
                }
                return dirty;
            }
            let op =
                json!({"op": "layout_put", "project": p.name, "base": sh.seq, "doc": doc.clone()});
            match self.layout_ask(core, p, op) {
                Some(rx) => sh.wait = Some((Wait::Put(doc), rx)),
                None => sh.retry_at = Instant::now() + RETRY,
            }
        }
        dirty
    }
    pub(super) fn layout_answer(
        &mut self,
        p: &Id,
        sh: &mut Shared,
        what: Wait,
        answer: Result<Value>,
    ) -> bool {
        let v = match answer {
            Ok(v) => v,
            Err(e) => {
                // An older pctl does not know the ops: leave that computer's layouts local.
                if format!("{e:#}").contains("unknown op") {
                    self.layout_off
                        .insert(p.machine.clone(), Instant::now() + OLD_PCTL);
                }
                sh.retry_at = Instant::now() + RETRY;
                return false;
            }
        };
        let seq = v["seq"].as_u64().unwrap_or(0);
        match what {
            Wait::Get => {
                sh.known = true;
                if !v["doc"].is_object() {
                    // Nothing shared yet: this app's arrangement is the first (put follows).
                    sh.seq = seq;
                    return false;
                }
                let theirs = v["doc"].clone();
                // What this app changed and has not published yet is kept: it is merged into the
                // newer document (and published on the next round), not overwritten by it.
                let unpublished = self.layout_text(p) != sh.text;
                let ops = self.takes_ops(p);
                let doc = match (unpublished, self.layout_doc(p)) {
                    // To an owner that takes operations: its document, with this app's own changes
                    // made again on top (the owner decides between them when they arrive).
                    // Not before a document was known: then this app's tabs were only its first
                    // guess, and the owner's stand.
                    (true, Some(ours)) if ops && sh.base.is_object() => {
                        sh.ops_base.get_or_insert(sh.seq);
                        super::ops::rebase(&theirs, &super::ops::diff(&sh.base, &ours))
                    }
                    (true, Some(ours)) => self.merged(&sh.base, &ours, &theirs),
                    _ => theirs.clone(),
                };
                sh.seq = seq;
                sh.base = theirs.clone();
                let changed = self.adopt_layout(p, &doc);
                // A document with ids that were repaired in reading is written back clean.
                let repaired = self.to_shared(p, self.read_shared(p, theirs.clone())) != theirs;
                sh.text = if unpublished || repaired {
                    theirs.to_string()
                } else {
                    self.layout_text(p)
                };
                changed
            }
            Wait::Ops(ours) => {
                if let Some(id) = &sh.tidy
                    && let Some(result) = v["results"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|r| r["id"] == *id)
                {
                    let say = result["say"]
                        .as_str()
                        .unwrap_or("Workers tidied")
                        .to_string();
                    sh.tidy = None;
                    self.say(say);
                }
                let refused = v["results"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|r| r["outcome"] == "refused")
                    .and_then(|r| r["say"].as_str())
                    .map(String::from);
                if let Some(why) = refused {
                    self.say(format!("Not done: {why}"));
                }
                // What the owner made of it is fetched next; what this app changed meanwhile is
                // merged into that, against what was sent.
                sh.text = ours.to_string();
                sh.base = ours;
                sh.known = false;
                false
            }
            Wait::Put(ours) => {
                if v["ok"] == true {
                    sh.seq = seq;
                    sh.text = ours.to_string();
                    sh.base = ours;
                    return false;
                }
                // Another app wrote first: its document and ours are merged tab by tab, and the
                // result is published on the next round if it differs from what is stored.
                let theirs = v["doc"].clone();
                if !theirs.is_object() {
                    sh.retry_at = Instant::now() + RETRY;
                    return false;
                }
                let doc = self.merged(&sh.base, &ours, &theirs);
                sh.seq = seq;
                sh.base = theirs.clone();
                sh.text = theirs.to_string();
                self.adopt_layout(p, &doc)
            }
        }
    }
    fn merged(&mut self, base: &Value, ours: &Value, theirs: &Value) -> Value {
        let (doc, lost) = merge_layouts(base, ours, theirs);
        if !lost.is_empty() {
            self.say(format!(
                "Tab changed on two devices at once; kept the other's: {}",
                lost.join(", ")
            ));
        }
        doc
    }
    /// Make the project's tabs the document's, keeping this device's place: the tab on screen by
    /// its id (the neighbour when it is gone), the focus in each tab by the cell's id, and the pane
    /// (screen, reader) of every cell that stays. Whether anything changed.
    pub(super) fn adopt_layout(&mut self, p: &Id, doc: &Value) -> bool {
        let before = self.layout_text(p);
        let named_before = self.names_in_cells(p);
        let Some(old) = self.tabs.get(p) else {
            return false;
        };
        let reuse: HashMap<String, u32> = old
            .cells()
            .into_iter()
            .filter_map(|c| Some((self.panes.get(&c)?.cid.clone(), c)))
            .collect();
        let old_cells = old.cells();
        let old_tree = old.tab().tree.clone();
        let old_active = old.tab().id.clone();
        let old_focused = *old.tab().tree.focused();
        let old_main = old.main.clone();
        let old_index = old.active;
        let old_focus: HashMap<String, String> = old
            .list
            .iter()
            .filter_map(|t| {
                let cell = *t.tree.focused();
                Some((t.id.clone(), self.panes.get(&cell)?.cid.clone()))
            })
            .collect();
        // Zoom is this device's view, not the document's: a zoomed tab stays zoomed on the cell it
        // zoomed (named by its cell id) as long as that cell is still the focused one.
        let old_zoom: HashMap<String, String> = old
            .list
            .iter()
            .filter(|t| t.tree.zoomed)
            .filter_map(|t| {
                let cell = *t.tree.focused();
                Some((t.id.clone(), self.panes.get(&cell)?.cid.clone()))
            })
            .collect();
        let doc = self.read_shared(p, doc.clone());
        let Some(mut new) = self.tabs_from_json(&doc, &reuse) else {
            return false;
        };
        for t in &mut new.list {
            let want = old_focus.get(&t.id);
            let at =
                t.tree.leaves().iter().position(|c| {
                    want.is_some_and(|w| self.panes.get(c).is_some_and(|x| &x.cid == w))
                });
            if let Some(i) = at {
                t.tree.focus = i;
            }
            let focused = self.panes.get(t.tree.focused()).map(|x| &x.cid);
            if t.tree.len() > 1 && focused.is_some() && old_zoom.get(&t.id) == focused {
                t.tree.zoomed = true;
            }
        }
        new.active = new
            .list
            .iter()
            .position(|t| t.id == old_active)
            .unwrap_or_else(|| old_index.min(new.list.len() - 1));
        if new.main != old_main
            && let Some((tab, at)) = new.locate(old_focused)
        {
            new.active = tab;
            new.list[tab].tree.focus = at;
        }
        let keep: HashSet<u32> = new.cells().into_iter().collect();
        self.tabs.insert(p.clone(), new);
        for c in old_cells.into_iter().filter(|c| !keep.contains(c)) {
            self.drop_cell(c);
        }
        if self.project.as_ref() == Some(p) && self.tree() != &old_tree {
            self.laid_out();
        }
        self.resolve_want_docs();
        // What the document took out was not the person's doing; what the person took out here and
        // the document has not seen yet still is (`note_removed` tells it next).
        let named = self.names_in_cells(p);
        let had = self.had_cells.entry(p.clone()).or_default();
        had.retain(|n| named.contains(n) || !named_before.contains(n));
        had.extend(named.difference(&named_before).cloned());
        self.layout_text(p) != before
    }
    /// Tell the computer that holds the project on screen which cell the person is in, so that
    /// what agents ask for on every other device leaves it alone. Sent when it changes; the record
    /// is dropped with this process.
    pub(super) fn publish_focus(&mut self, core: &Core) {
        let now = self.project.clone().and_then(|p| {
            let tabs = self.tabs.get(&p)?;
            if !tabs.settled {
                return None;
            }
            let cell = self.panes.get(self.tree().focused())?.cid.clone();
            Some((
                p.machine.clone(),
                p.name.clone(),
                tabs.tab().id.clone(),
                cell,
            ))
        });
        if now == self.focus_sent {
            return;
        }
        if let Some((machine, ..)) = &self.focus_sent
            && now.as_ref().is_none_or(|n| n.0 != *machine)
        {
            self.send_focus(core, machine, None);
        }
        if let Some((machine, project, tab, cell)) = &now {
            let f = json!({"app": self.app_id, "project": project, "tab": tab, "cell": cell});
            self.send_focus(core, machine, Some(f));
        }
        self.focus_sent = now;
    }
    /// The app leaves: the records of where its person was go.
    pub(super) fn clear_focus(&mut self, core: &Core) {
        if let Some((machine, ..)) = self.focus_sent.take() {
            self.send_focus(core, &machine, None);
        }
    }
    fn send_focus(&self, core: &Core, machine: &str, focus: Option<Value>) {
        if machine.is_empty() {
            let _ = core.set_app_focus(focus.as_ref(), "");
        } else if let Some(m) = self.mach(machine)
            && m.unusable().is_none()
        {
            let op = match focus {
                Some(mut f) => {
                    f["op"] = json!("focus");
                    f
                }
                None => json!({"op": "focus", "clear": true}),
            };
            let _ = m.request(op, None);
        }
    }
    /// A cell the shared layout gives a document: show it once this app has listed the document.
    pub(super) fn resolve_want_docs(&mut self) {
        let want: Vec<(u32, Id)> = self
            .panes
            .iter()
            .filter_map(|(c, p)| Some((*c, p.want_doc.clone()?)))
            .collect();
        for (cell, doc) in want {
            let row = self
                .docs
                .iter()
                .find(|d| d.machine == doc.machine && d.id == doc.name)
                .cloned();
            if let Some(row) = row.filter(|d| d.native)
                && self.put_doc(cell, &row)
                && let Some(p) = self.panes.get_mut(&cell)
            {
                p.want_doc = None;
            }
        }
    }
}

/// Two devices changed a project's arrangement from the same `base`: `ours` is what this one wanted,
/// `theirs` what is stored. Tab by tab (by id): a tab only one side changed is taken from that side
/// (a deleted tab counts as a change); a tab both changed is the stored one (the newer write wins), and
/// its name is listed. Tabs follow the stored order, with the tabs only this device added at the end;
/// the agents already placed are joined. Two devices that seeded at once have no common start: the
/// stored document stands. Returns the merged document and the names of the tabs whose change was
/// given up.
pub fn merge_layouts(base: &Value, ours: &Value, theirs: &Value) -> (Value, Vec<String>) {
    if base.is_null() {
        return (theirs.clone(), vec![]);
    }
    let tabs = |d: &Value| -> Vec<Value> { d["tabs"].as_array().cloned().unwrap_or_default() };
    let find = |list: &[Value], id: &str| list.iter().find(|t| t["id"] == id).cloned();
    let (b, o, t) = (tabs(base), tabs(ours), tabs(theirs));
    let mut out: Vec<Value> = vec![];
    let mut lost = vec![];
    let mut seen: Vec<String> = vec![];
    // The order is the stored one, unless only this device moved tabs.
    let order = |l: &[Value]| -> Vec<String> {
        l.iter()
            .filter_map(|x| x["id"].as_str().map(String::from))
            .collect()
    };
    let (first, second) = if order(&o) != order(&b) && order(&t) == order(&b) {
        (&o, &t)
    } else {
        (&t, &o)
    };
    let ids = first
        .iter()
        .chain(second.iter())
        .filter_map(|x| x["id"].as_str().map(String::from));
    for id in ids {
        if seen.contains(&id) {
            continue;
        }
        seen.push(id.clone());
        let (bt, ot, tt) = (find(&b, &id), find(&o, &id), find(&t, &id));
        let pick = match (ot != bt, tt != bt) {
            (true, false) => ot,
            (false, _) => tt,
            (true, true) => {
                if ot != tt {
                    let name = tt
                        .as_ref()
                        .or(ot.as_ref())
                        .and_then(|x| x["name"].as_str())
                        .unwrap_or("a tab");
                    lost.push(name.to_string());
                }
                tt
            }
        };
        out.extend(pick);
    }
    let union = |key: &str| {
        let mut all: Vec<String> = ours[key]
            .as_array()
            .into_iter()
            .chain(theirs[key].as_array())
            .flatten()
            .filter_map(|n| n.as_str().map(String::from))
            .collect();
        all.sort();
        all.dedup();
        all
    };
    // A union: a name one side just took out (`prune`, `forget_reused_names`) comes back from the
    // other, and the next list takes it out again; one more write, the same end.
    let (placed, closed) = (union("placed"), union("closed"));
    // The stored side's id for a name both know: the newer write.
    let mut agent_ids = ours["agent_ids"].as_object().cloned().unwrap_or_default();
    agent_ids.extend(theirs["agent_ids"].as_object().cloned().unwrap_or_default());
    let mut opens = serde_json::Map::new();
    for d in [ours, theirs] {
        for (k, n) in d["opens"].as_object().into_iter().flatten() {
            let n = n
                .as_u64()
                .unwrap_or(0)
                .max(opens.get(k).and_then(Value::as_u64).unwrap_or(0));
            opens.insert(k.clone(), json!(n));
        }
    }
    let applied = ours["applied_places"]
        .as_u64()
        .max(theirs["applied_places"].as_u64())
        .unwrap_or(0);
    // The arrangement for a main one side made and the other did not know of stays; both: stored.
    let main = if ours["main"] != base["main"] && theirs["main"] == base["main"] {
        &ours["main"]
    } else {
        &theirs["main"]
    };
    (
        json!({"tabs": out, "placed": placed, "closed": closed, "agent_ids": agent_ids, "applied_places": applied, "opens": opens, "main": main}),
        lost,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(id: &str, name: &str, pinned: bool) -> Value {
        json!({"id": id, "name": name, "pinned": pinned, "tree": {"cell": id}})
    }
    fn doc(tabs: Vec<Value>) -> Value {
        json!({"tabs": tabs, "placed": []})
    }

    #[test]
    fn tabs_one_device_moved_stay_moved_unless_the_stored_order_changed_too() {
        let (a, b, c) = (
            tab("a", "a", false),
            tab("b", "b", false),
            tab("c", "c", false),
        );
        let base = doc(vec![a.clone(), b.clone(), c.clone()]);
        let ours = doc(vec![c.clone(), a.clone(), b.clone()]);
        // Another device only renamed b: our order stands, with its change.
        let mut b2 = b.clone();
        b2["name"] = json!("bee");
        let theirs = doc(vec![a.clone(), b2.clone(), c.clone()]);
        let (m, _) = merge_layouts(&base, &ours, &theirs);
        let ids: Vec<&str> = m["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["c", "a", "b"]);
        assert_eq!(m["tabs"][2]["name"], "bee");
        // Both moved tabs: the stored order.
        let theirs = doc(vec![b.clone(), a.clone(), c.clone()]);
        let (m, _) = merge_layouts(&base, &ours, &theirs);
        let ids: Vec<&str> = m["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["b", "a", "c"]);
    }
    #[test]
    fn a_tab_only_one_device_changed_comes_from_that_device_and_a_double_change_keeps_the_stored_one()
     {
        let base = doc(vec![tab("a", "main", false), tab("b", "workers 1", false)]);
        // We pinned a and added c; they renamed b.
        let ours = doc(vec![
            tab("a", "main", true),
            tab("b", "workers 1", false),
            tab("c", "tab 1", false),
        ]);
        let theirs = doc(vec![tab("a", "main", false), tab("b", "crew", false)]);
        let (m, lost) = merge_layouts(&base, &ours, &theirs);
        let names: Vec<(&str, bool)> = m["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| (t["name"].as_str().unwrap(), t["pinned"].as_bool().unwrap()))
            .collect();
        assert_eq!(names, [("main", true), ("crew", false), ("tab 1", false)]);
        assert!(lost.is_empty());
        // Both changed a: the stored one stays, and the loser is told.
        let theirs = doc(vec![tab("a", "front", false), tab("b", "workers 1", false)]);
        let (m, lost) = merge_layouts(&base, &ours, &theirs);
        assert_eq!(m["tabs"][0]["name"], "front");
        assert_eq!(lost, ["front"]);
        // They closed b and we did not touch it: it is gone.
        let theirs = doc(vec![tab("a", "main", false)]);
        let ours = doc(vec![tab("a", "main", false), tab("b", "workers 1", false)]);
        let (m, _) = merge_layouts(&base, &ours, &theirs);
        assert_eq!(m["tabs"].as_array().unwrap().len(), 1);
        // No common start (both seeded): the stored document stands.
        assert_eq!(merge_layouts(&Value::Null, &ours, &theirs).0, theirs);
        // Placed agents are joined.
        let (m, _) = merge_layouts(
            &doc(vec![]),
            &json!({"tabs": [], "placed": ["x", "y"]}),
            &json!({"tabs": [], "placed": ["y", "z"]}),
        );
        assert_eq!(m["placed"], json!(["x", "y", "z"]));
        // The main the tabs were arranged for: the side that changed it, else the stored one.
        let with = |main: Value| json!({"tabs": [], "placed": [], "main": main});
        let (a, b) = (with(json!("a")), with(json!("b")));
        assert_eq!(merge_layouts(&a, &b, &a).0["main"], "b");
        assert_eq!(merge_layouts(&a, &a, &b).0["main"], "b");
        assert_eq!(merge_layouts(&a, &b, &with(json!("c"))).0["main"], "c");
    }
}
