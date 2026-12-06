//! The arrangement of a project (its tabs, cells, pins and placements) lives with the project, in
//! the state of the computer whose registry holds it, and every app that shows the project reads and
//! writes it there: `<state>/layout/<project id>.json`, `{seq, doc, log}`. Apps either write the
//! whole document (`layout_put`, a compare-and-swap on `seq`) or send operations, which this
//! computer applies in arrival order under the project's own lock (`layout_apply`, `app::ops`);
//! `log` keeps the last ones, so an app catches up with `layout_since` and a resent operation gets
//! its first answer.
use crate::app::ops::{self, Ctx, Doc, Op, Outcome, Role, Session};
use crate::{Core, atomic_json};
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// A document bigger than this is refused (a layout is a few KB).
const MAX_DOC: usize = 256 * 1024;
/// Operations kept in a layout's file for `layout_since`; an app further behind gets the document.
const LOG: usize = 256;
/// The most operations one request may carry.
const MAX_OPS: usize = 64;
/// From this day (2026-11-05 UTC, two weeks after older apps' writes became operations) an older
/// app's whole-document writes are refused unless `[layout] old_clients = "convert"` says otherwise.
pub const OLD_CLIENTS_READ_ONLY_FROM: u64 = 1_793_836_800;
pub const OLD_CLIENTS_DATE: &str = "2026-11-05";

/// The tree without the cells that show one of `out` (this computer's sessions); None when nothing
/// is left.
fn without(n: &Value, out: &HashSet<String>) -> Option<Value> {
    if n.get("split").is_some() {
        return match (without(&n["a"], out), without(&n["b"], out)) {
            (Some(a), Some(b)) => {
                let mut m = n.clone();
                m["a"] = a;
                m["b"] = b;
                Some(m)
            }
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        };
    }
    let here = n["machine"].as_str().unwrap_or_default().is_empty();
    (!(here && n["agent"].as_str().is_some_and(|a| out.contains(a)))).then(|| n.clone())
}
fn first_cell(n: &Value) -> Value {
    if n.get("split").is_some() {
        first_cell(&n["a"])
    } else {
        n["cell"].clone()
    }
}
#[cfg(test)]
thread_local! {
    static TEST_OLD_CLIENT_CONFIG: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

/// `[layout] old_clients` in config.toml: `convert` or `read-only`; by date when unset.
fn old_clients_read_only() -> bool {
    #[cfg(test)]
    if let Some(config) = TEST_OLD_CLIENT_CONFIG.with(|value| value.get()) {
        return read_only_in(config, crate::now());
    }
    let config = crate::app::keys::config_path().and_then(|p| fs::read_to_string(p).ok());
    read_only_in(config.as_deref().unwrap_or_default(), crate::now())
}
fn read_only_in(config: &str, now: u64) -> bool {
    let set = crate::app::keys::section(config, "layout")
        .into_iter()
        .rev()
        .find(|(k, _)| k == "old_clients")
        .map(|(_, v)| v);
    match set.as_deref() {
        Some("read-only") => true,
        Some("convert") => false,
        _ => now >= OLD_CLIENTS_READ_ONLY_FROM,
    }
}

/// How long a stopped session keeps its cell (a restart passes through stopped), and how long a
/// placed session may be without a cell before it is placed again (a person's change of cells and
/// the record that the person took it out can arrive apart), and how long a new session waits for
/// the cell of the app that started it (a split's shell, a document's viewer).
const STOP_WAIT: Duration = Duration::from_secs(10);
const LOST_WAIT: Duration = Duration::from_secs(5);
const NEW_WAIT: Duration = Duration::from_secs(3);
/// How long the person has been elsewhere, after reading it, before the agents' document cell closes
/// (user 2026-10-23: ten minutes). `PCTL_DOC_AWAY_SECS` sets it for tests.
fn doc_away() -> Duration {
    let secs = std::env::var("PCTL_DOC_AWAY_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(600);
    Duration::from_secs(secs)
}
/// A `pctl show --open` the owner acts on: shown this many seconds ago at most (it runs as the
/// command returns; older asks were the apps' to act on).
const OPEN_WITHIN: u64 = 60;
/// How long a run that ended stays so before the owner gives its cell on screen a shell (and ends
/// a dead pane): a restart passes through stopped.
const EXITED_WAIT: Duration = Duration::from_secs(1);

/// What a long-lived process of the owner (its app, a bridge) remembers between looks: since when
/// a session was seen stopped with a cell, or placed without one.
#[derive(Default)]
pub struct AutoWait {
    since: HashMap<String, Instant>,
}
impl AutoWait {
    /// Whether the condition behind `key` has held for `wait`; `seen` keeps the keys still true.
    fn waited(&mut self, key: String, wait: Duration, seen: &mut HashSet<String>) -> bool {
        let at = *self.since.entry(key.clone()).or_insert_with(Instant::now);
        seen.insert(key);
        at.elapsed() >= wait
    }
}

/// A long-lived process of the owner (its app's observer, each bridge) arranging the layouts of
/// this computer's projects (`Core::layout_auto`): when something it goes by moved (the registry
/// or tell queue, a layout, a `pctl place` request), while a wait runs, and at least every 5 s (a
/// cell a person was in may be free now). Several such processes agree: what one did, the next
/// finds done.
#[derive(Default)]
pub struct Arranger {
    wait: AutoWait,
    /// Each session's status and run at the last list (by agent id), to tell a run that ended.
    runs: HashMap<String, (String, String)>,
    /// Runs that ended (agent id: since when, the run), handed to `Core::settle_ended` when due.
    ended: HashMap<String, (Instant, String)>,
    seen: Option<(Value, Instant)>,
}
impl Arranger {
    /// `sig` is `bridge::inputs_signature` (the registry and the tell queue).
    /// `list`: the sessions as this process last listed them (a run that ended since the list
    /// before is settled, `Core::settle_ended`).
    pub fn look(&mut self, core: &Core, sig: u64, list: Option<&Value>) {
        if let Some(sessions) = list.and_then(|l| l["sessions"].as_array()) {
            let now: HashMap<String, (String, String)> = sessions
                .iter()
                .filter(|s| s["viewer"] != true)
                .filter_map(|s| {
                    let run = s["run_id"].as_str().unwrap_or_default();
                    Some((
                        s["agent_id"].as_str()?.into(),
                        (s["status"].as_str()?.into(), run.into()),
                    ))
                })
                .collect();
            for (id, (status, _)) in &now {
                if !matches!(status.as_str(), "stopped" | "exited") {
                    self.ended.remove(id);
                } else if let Some((was, run)) = self.runs.get(id)
                    && !matches!(was.as_str(), "stopped" | "exited" | "lost" | "starting")
                    && !run.is_empty()
                {
                    self.ended
                        .entry(id.clone())
                        .or_insert((Instant::now(), run.clone()));
                }
            }
            self.runs = now;
        }
        let seen = || {
            let places = core.place_list();
            json!([
                sig,
                core.layout_seqs_by_id(),
                places.len(),
                places.iter().map(|q| q.seq).max()
            ])
        };
        let now = seen();
        let due = match &self.seen {
            Some((was, at)) => {
                *was != now
                    || at.elapsed() >= Duration::from_secs(5)
                    || !self.wait.since.is_empty()
                    || !self.ended.is_empty()
            }
            None => true,
        };
        if !due {
            return;
        }
        let ripe: Vec<(String, String)> = self
            .ended
            .iter()
            .filter(|(_, (at, _))| at.elapsed() >= EXITED_WAIT)
            .map(|(id, (_, run))| (id.clone(), run.clone()))
            .collect();
        for (id, _) in &ripe {
            self.ended.remove(id);
        }
        let _ = core.settle_ended(&ripe);
        core.settle_mains();
        if let Ok(r) = core.registry() {
            for p in &r.projects {
                let _ = core.layout_auto(&p.id, Some(&mut self.wait));
            }
        }
        // What the arranging wrote is part of what it saw.
        self.seen = Some((seen(), Instant::now()));
    }
}

/// The answer word for an outcome, and its words for the person.
fn outcome(o: &Outcome) -> (&'static str, &str) {
    match o {
        Outcome::Applied(s) => ("applied", s),
        Outcome::Noop(s) => ("noop", s),
        Outcome::Retargeted(s) => ("retargeted", s),
        Outcome::Refused(s) => ("refused", s),
    }
}
/// What an operation changes, for telling whose change it overrode.
fn target(op: &Value) -> Option<String> {
    let a = &op["args"];
    a["tab"].as_str().or(a["cell"].as_str()).map(String::from)
}

impl Core {
    fn layout_path(&self, project: &str) -> Result<PathBuf> {
        let r = self.registry()?;
        let p = r
            .projects
            .iter()
            .find(|p| p.id == project || p.name == project)
            .with_context(|| format!("project not found: {project}"))?;
        Ok(self.state.join("layout").join(format!("{}.json", p.id)))
    }
    fn layout_read(&self, project: &str) -> Result<(u64, Value)> {
        let v = read_file(&self.layout_path(project)?);
        Ok((v["seq"].as_u64().unwrap_or(0), v["doc"].clone()))
    }
    /// The project's own lock: changes to one project's layout wait for each other, not for the
    /// registry or another project's. Never taken while holding the registry lock's opposite: the
    /// registry lock may be held around it, never inside it.
    fn layout_lock(&self, path: &Path) -> Result<fs::File> {
        fs::create_dir_all(path.parent().context("layout folder")?)?;
        let f = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("lock"))?;
        f.lock_exclusive()?;
        Ok(f)
    }
    /// What the computer that holds the project knows when it applies: each session of the
    /// project (its role, registration, whether it has a run) and the cells people are in.
    fn layout_ctx(&self, project: &str) -> Result<Ctx> {
        let r = self.registry()?;
        let p = r
            .projects
            .iter()
            .find(|p| p.id == project || p.name == project)
            .context("project not found")?;
        let main = r.project_main(&p.id).ok().flatten().map(|a| a.id.clone());
        let sessions = r
            .agents
            .iter()
            .filter(|a| a.project_id == p.id && !crate::docs::is_viewer(&a.argv))
            .map(|a| Session {
                name: a.name.clone(),
                agent_id: a.id.clone(),
                role: if main.as_ref() == Some(&a.id) {
                    Role::Main
                } else if ops::is_terminal_name(&p.name, &a.name) {
                    Role::Terminal
                } else {
                    Role::Worker
                },
                stopped: !r.runs.iter().any(|x| x.agent_id == a.id),
            })
            .collect();
        let foci: Vec<_> = self
            .app_foci()
            .into_iter()
            .filter(|f| f["project"] == p.name.as_str())
            .collect();
        let in_use = foci
            .iter()
            .filter_map(|f| Some(f["cell"].as_str()?.to_string()))
            .collect();
        let viewed_tabs = foci
            .iter()
            .filter_map(|f| Some(f["tab"].as_str()?.to_string()))
            .collect();
        Ok(Ctx {
            sessions,
            in_use,
            viewed_tabs,
        })
    }
    /// Apply operations to the project's layout in the order given, each once: one whose id the
    /// log has gets its first answer again. `from_owner` is false for a request from an app, which
    /// may only send a person's operations (the automatic ones are this computer's to make).
    /// `{seq, results: [{id, outcome, say, seq?, overrode?}]}`.
    pub fn layout_apply(&self, project: &str, ops: &[Value], from_owner: bool) -> Result<Value> {
        ensure!(ops.len() <= MAX_OPS, "too many operations in one request");
        let path = self.layout_path(project)?;
        let _lock = self.layout_lock(&path)?;
        let ctx = self.layout_ctx(project)?;
        let stored = read_file(&path);
        let mut seq = stored["seq"].as_u64().unwrap_or(0);
        let mut log: Vec<Value> = stored["log"].as_array().cloned().unwrap_or_default();
        let first = ops.first().and_then(|o| o["id"].as_str()).unwrap_or("seed");
        let mut doc = Doc::parse(&stored["doc"], first);
        let mut changed = false;
        let mut results = vec![];
        for o in ops {
            let id = o["id"].as_str().filter(|i| !i.is_empty() && i.len() <= 64);
            let Some(id) = id else {
                results.push(
                    json!({"id": o["id"], "outcome": "refused", "say": "an operation needs an id"}),
                );
                continue;
            };
            if let Some(e) = log.iter().find(|e| e["op"]["id"] == id) {
                results.push(e["result"].clone());
                continue;
            }
            let kind = o["kind"].as_str().unwrap_or_default();
            let parsed: Option<Op> = serde_json::from_value(o.clone()).ok();
            let out = match parsed {
                None => Outcome::Refused(format!("unknown operation {kind}")),
                Some(_) if kind.starts_with("auto.") && !from_owner => {
                    Outcome::Refused("an automatic operation is the owner's".into())
                }
                Some(op) => doc.apply(&op, id, seq + 1, &ctx),
            };
            let (word, say) = outcome(&out);
            let mut result = json!({"id": id, "outcome": word, "say": say});
            if out.changed() {
                seq += 1;
                changed = true;
                result["seq"] = json!(seq);
                // A person's change the sender had not seen, to the same tab or cell, from another
                // device: the later one stands, and the sender is told whose it replaced.
                let base = o["base"].as_u64().unwrap_or(seq);
                let mine = target(o);
                if let Some(e) = log.iter().rev().find(|e| {
                    e["seq"].as_u64().is_some_and(|s| s > base)
                        && e["op"]["actor"] == "person"
                        && e["op"]["device"] != o["device"]
                        && mine.is_some()
                        && target(&e["op"]) == mine
                }) {
                    result["overrode"] = json!({"device": e["op"]["device"], "kind": e["op"]["kind"], "seq": e["seq"]});
                }
            }
            let mut entry = json!({"op": o, "result": result.clone()});
            if out.changed() {
                entry["seq"] = json!(seq);
            }
            log.push(entry);
            results.push(result);
        }
        let excess = log.len().saturating_sub(LOG);
        log.drain(..excess);
        let doc = if changed {
            doc.to_json()
        } else {
            stored["doc"].clone()
        };
        ensure!(doc.to_string().len() <= MAX_DOC, "the layout is too big");
        atomic_json(&path, &json!({"seq": seq, "doc": doc, "log": log}))?;
        Ok(json!({"seq": seq, "results": results}))
    }
    pub fn layout_tidy(&self, project: Option<&str>) -> Result<Value> {
        let actor = crate::action::Actor::from_env(self);
        actor.require_bound(self)?;
        let p = crate::find::one_project(&self.registry()?, project)?;
        self.layout_apply(
            &p.id,
            &[json!({"id": crate::id(), "kind": "workers.tidy",
            "actor": actor.label(), "device": "cli"})],
            false,
        )
    }
    /// Runs that ended (agent id, the run), `EXITED_WAIT` after: a session running again (a restart)
    /// is left alone; a dead pane is stopped (so Restart works, and every app shows its card); a
    /// shell whose own program quit goes with its cell. No shell takes an agent's cell: the person
    /// asks for one on the card (Exit to shell).
    pub fn settle_ended(&self, ended: &[(String, String)]) -> Result<()> {
        if ended.is_empty() {
            return Ok(());
        }
        let r = self.registry()?;
        let foci = self.app_foci();
        for (id, run) in ended {
            let (Some(a), live) = (
                r.agents.iter().find(|a| a.id == *id),
                r.runs.iter().find(|x| x.agent_id == *id),
            ) else {
                continue;
            };
            if live.is_some_and(|x| x.id != *run) {
                continue;
            }
            let Some(p) = r.projects.iter().find(|p| p.id == a.project_id) else {
                continue;
            };
            // A shell whose own program quit (the person typed `exit`): it goes with its cell, as
            // when the person closes it, and no shell takes its place (`place::closes_on_exit`).
            if live.is_some() && ops::is_terminal_name(&p.name, &a.name) {
                let end = crate::action::Action::SessionEnd {
                    name: a.name.clone(),
                    note: None,
                    outcome: None,
                    run: Some(run.clone()),
                };
                // The person in that cell typed `exit`: theirs; else (nobody is in it) the owner's.
                let cell = Doc::parse(&self.layout_read(&p.id)?.1, "auto").cell_id_of(&a.name);
                let actor = foci
                    .iter()
                    .find(|f| cell.is_some() && f["cell"].as_str() == cell.as_deref())
                    .and_then(|f| f["device"].as_str())
                    .map_or(crate::action::Actor::Auto { rule: "run_end" }, |d| {
                        crate::action::Actor::Person { device: d.into() }
                    });
                crate::action::do_action(self, &actor, end);
                continue;
            }
            if live.is_some() {
                // The dead run that was seen, so a run started since is not stopped.
                let stop = crate::action::Action::SessionStop {
                    target: id.clone(),
                    run: Some(run.clone()),
                };
                crate::action::do_action(
                    self,
                    &crate::action::Actor::Auto { rule: "run_end" },
                    stop,
                );
            }
        }
        Ok(())
    }
    /// The owner's own arrangement of the project, the rules the apps ran before (`app::ops`):
    /// each session placed by role, a session gone pruned, a name used again by a new session
    /// forgotten, the main arranged, `pctl place` requests acted on once, emptied workers tabs
    /// gone; with `wait` (a long-lived process), a new session placed after `NEW_WAIT`, a stopped
    /// session's cell released after `STOP_WAIT` and a placed session that lost its cell placed
    /// again after `LOST_WAIT` (without, as the command that added it returns, at once). Only
    /// the operations that change something are applied and logged (`actor: auto`), so a look with
    /// nothing to do writes nothing. A project with no document yet is left to the first app.
    pub fn layout_auto(&self, project: &str, wait: Option<&mut AutoWait>) -> Result<Value> {
        let path = self.layout_path(project)?;
        let _lock = self.layout_lock(&path)?;
        let ctx = self.layout_ctx(project)?;
        let r = self.registry()?;
        let p = r
            .projects
            .iter()
            .find(|p| p.id == project || p.name == project)
            .context("project not found")?;
        let requests: Vec<_> = self
            .place_list()
            .into_iter()
            .filter(|q| q.project == p.name)
            .collect();
        let stored = read_file(&path);
        let mut seq = stored["seq"].as_u64().unwrap_or(0);
        if !stored["doc"].is_object() {
            return Ok(json!({"seq": seq, "applied": 0}));
        }
        let mut log: Vec<Value> = stored["log"].as_array().cloned().unwrap_or_default();
        let mut doc = Doc::parse(&stored["doc"], "auto");
        let mut ops: Vec<Value> = vec![];
        let op = |kind: &str, args: Value| json!({"kind": kind, "args": args});
        let log_op = |o: Value, id: &str, seq: u64, out: &Outcome, log: &mut Vec<Value>| {
            let (word, say) = outcome(out);
            let mut o = o;
            o["id"] = json!(id);
            o["actor"] = json!("auto");
            o["device"] = json!("owner");
            log.push(json!({"op": o, "seq": seq, "result": {"id": id, "outcome": word, "say": say, "seq": seq}}));
        };
        let mut count = 0;
        // A session renamed since its marks were written is the same session: its cells and marks
        // take the new name first, so it is neither pruned as gone nor placed as new.
        let renames: Vec<(String, String)> = doc
            .marks()
            .2
            .iter()
            .filter(|(n, _)| !ctx.sessions.iter().any(|s| &s.name == *n))
            .filter_map(|(n, i)| {
                let s = ctx.sessions.iter().find(|s| &s.agent_id == i)?;
                Some((n.clone(), s.name.clone()))
            })
            .collect();
        for (from, to) in renames {
            let o = op("auto.rename", json!({"from": from, "to": to}));
            let id = format!("auto-{}-rename", seq + 1);
            let out = doc.apply(&Op::Rename { from, to }, &id, seq + 1, &ctx);
            if out.changed() {
                seq += 1;
                count += 1;
                log_op(o, &id, seq, &out, &mut log);
            }
        }
        let (placed, closed, ids) = {
            let (p, c, i) = doc.marks();
            (p.clone(), c.clone(), i.clone())
        };
        // A name used again by a new session is that session's, not the old one's.
        let reused: Vec<&String> = placed
            .union(&closed)
            .filter(|n| {
                let now = ctx.sessions.iter().find(|s| &s.name == *n);
                now.is_some_and(|s| ids.get(*n).is_some_and(|i| *i != s.agent_id))
            })
            .collect();
        if !reused.is_empty() {
            ops.push(op("marks", json!({"unplaced": reused, "unclosed": reused})));
        }
        // Gone means from this computer: a cell may show another project's session or a viewer.
        for gone in placed
            .union(&closed)
            .filter(|n| !r.agents.iter().any(|a| &a.name == *n))
        {
            ops.push(op("auto.prune", json!({"agent": gone})));
        }
        let mut order: Vec<&Session> = ctx.sessions.iter().collect();
        order.sort_by_key(|s| match s.role {
            Role::Main => 0,
            Role::Terminal => 1,
            Role::Worker => 2,
        });
        let mut seen = HashSet::new();
        let mut wait = wait;
        // Free stopped cells before any new worker chooses a tab in this pass.
        for s in &order {
            if doc.has_cell(&s.name)
                && s.stopped
                && s.role != Role::Main
                && wait.as_deref_mut().is_some_and(|w| {
                    w.waited(format!("{project}/stop/{}", s.name), STOP_WAIT, &mut seen)
                })
            {
                ops.push(op("auto.release", json!({"agent": s.name})));
            }
        }
        for s in &order {
            let has = doc.has_cell(&s.name);
            let reused_now = reused.contains(&&s.name);
            let was_placed = placed.contains(&s.name) && !reused_now;
            let was_closed = closed.contains(&s.name) && !reused_now;
            if !has && !was_closed {
                let lost = was_placed
                    && wait.as_deref_mut().is_some_and(|w| {
                        w.waited(format!("{project}/lost/{}", s.name), LOST_WAIT, &mut seen)
                    });
                let new = !was_placed
                    && wait.as_deref_mut().is_none_or(|w| {
                        w.waited(format!("{project}/new/{}", s.name), NEW_WAIT, &mut seen)
                    });
                if new || lost {
                    ops.push(op("auto.place", json!({"agent": s.name})));
                }
            }
        }
        // The agents' document cell closes once the person has read its document and has been
        // elsewhere for `doc_away()` (the document stays in the reader's Shown list).
        let listed = self.project_listed_documents(&p.name).unwrap_or_default();
        if let (Some((n, id)), Some(w)) = (doc.agent_doc(), wait.as_deref_mut()) {
            let cell = doc.cell_id(n).to_string();
            let read = listed.iter().find(|d| d.id == id).is_some_and(|d| !d.new);
            if read
                && !ctx.in_use.contains(&cell)
                && w.waited(format!("{project}/away/{cell}"), doc_away(), &mut seen)
            {
                let name: String = listed
                    .iter()
                    .find(|d| d.id == id)
                    .map_or(id.clone(), |d| d.title.chars().take(20).collect());
                ops.push(op("auto.close_doc", json!({"cell": cell, "name": name})));
            }
        }
        if let Some(w) = wait {
            let mine = format!("{project}/");
            w.since
                .retain(|k, _| !k.starts_with(&mine) || seen.contains(k));
        }
        ops.push(json!({"kind": "auto.arrange_main"}));
        // A document that never recorded one starts from the newest request, acting on none: the
        // requests before it were for a layout that is gone.
        let applied = doc.applied_places().unwrap_or(0);
        let asked: Vec<(Value, u64)> = requests
            .iter()
            .filter(|q| q.seq > applied)
            .map(|q| {
                let args = json!({"by": q.by, "who": q.who, "away": q.way == "away"});
                (op("auto.place_request", args), q.seq)
            })
            .collect();
        for (i, o) in ops.into_iter().enumerate() {
            let Ok(parsed) = serde_json::from_value::<Op>(o.clone()) else {
                continue;
            };
            let id = format!("auto-{}-{i}", seq + 1);
            let out = doc.apply(&parsed, &id, seq + 1, &ctx);
            if !out.changed() {
                continue;
            }
            seq += 1;
            count += 1;
            log_op(o, &id, seq, &out, &mut log);
        }
        // Then each `pctl place` request once (its sessions are in place now), done or not: the answer is for the person either way, and
        // the record that it was acted on goes with it.
        for (o, at) in asked {
            let Ok(parsed) = serde_json::from_value::<Op>(o.clone()) else {
                continue;
            };
            let id = format!("auto-{}-place", seq + 1);
            let out = doc.apply(&parsed, &id, seq + 1, &ctx);
            let mark = Op::Marks {
                placed: vec![],
                unplaced: vec![],
                closed: vec![],
                unclosed: vec![],
                ids: Default::default(),
                main: None,
                applied_places: Some(at),
                opens: Default::default(),
            };
            doc.apply(&mark, &id, seq + 1, &ctx);
            seq += 1;
            count += 1;
            log_op(o, &id, seq, &out, &mut log);
        }
        // A document open in a cell as the other form than its kind asks now (a fragment shown as text
        // before it was a page): the cell takes the form, with nobody having to show it again.
        for d in &listed {
            let Some(shows) = crate::docs::owner_shows(d) else {
                continue;
            };
            let o = op(
                "auto.reform_doc",
                json!({"shows": shows, "name": d.title.chars().take(20).collect::<String>()}),
            );
            let id = format!("auto-{}-reform", seq + 1);
            if let Ok(parsed) = serde_json::from_value::<Op>(o.clone()) {
                let out = doc.apply(&parsed, &id, seq + 1, &ctx);
                if out.changed() {
                    seq += 1;
                    count += 1;
                    log_op(o, &id, seq, &out, &mut log);
                }
            }
        }
        // Then each `pctl show --open` of a document the apps draw themselves, once per ask: beside
        // the agent that showed it, else in a tab of its own. An ask from before the document, or
        // (a document from before this) older than `OPEN_WITHIN`, only sets the mark: it was the
        // apps' to act on. A PDF or another file that needs a reader program stays with the apps,
        // where a person is.
        let now = crate::now();
        let from = doc.opens_from().unwrap_or(now.saturating_sub(OPEN_WITHIN));
        for d in listed {
            let Some(way) = d.open.as_deref() else {
                continue;
            };
            let Some(shows) = crate::docs::owner_shows(&d) else {
                continue;
            };
            if d.open_seq <= doc.opened(&d.id) {
                continue;
            }
            let id = format!("auto-{}-open", seq + 1);
            if d.shown >= from && now.saturating_sub(d.shown) <= OPEN_WITHIN {
                let name: String = d.title.chars().take(20).collect();
                let by = d.by.clone().unwrap_or_default();
                let o = op(
                    "auto.open_doc",
                    json!({"by": by, "shows": shows, "tab": way == "tab", "name": name}),
                );
                if let Ok(parsed) = serde_json::from_value::<Op>(o.clone()) {
                    let out = doc.apply(&parsed, &id, seq + 1, &ctx);
                    log_op(o, &id, seq + 1, &out, &mut log);
                }
            }
            let mark = Op::Marks {
                placed: vec![],
                unplaced: vec![],
                closed: vec![],
                unclosed: vec![],
                ids: Default::default(),
                main: None,
                applied_places: None,
                opens: [(d.id.clone(), json!(d.open_seq))].into_iter().collect(),
            };
            doc.apply(&mark, &id, seq + 1, &ctx);
            seq += 1;
            count += 1;
        }
        // Last: a workers tab the requests and placing left empty goes.
        let drop = json!({"kind": "auto.drop_empty_workers"});
        if let Ok(parsed) = serde_json::from_value::<Op>(drop.clone()) {
            let id = format!("auto-{}-drop", seq + 1);
            let out = doc.apply(&parsed, &id, seq + 1, &ctx);
            if out.changed() {
                seq += 1;
                count += 1;
                log_op(drop, &id, seq, &out, &mut log);
            }
        }
        let tidy = json!({"kind": "auto.tidy_workers"});
        let id = format!("auto-{}-tidy", seq + 1);
        let out = doc.apply(&Op::AutoTidyWorkers, &id, seq + 1, &ctx);
        if out.changed() {
            seq += 1;
            count += 1;
            log_op(tidy, &id, seq, &out, &mut log);
        }
        if count == 0 {
            if doc.arranged_main() == stored["doc"]["main"].as_str() {
                return Ok(json!({"seq": seq, "applied": 0}));
            }
            // An already-correct main still needs its assignment recorded before a personal split.
            seq += 1;
            log_op(
                json!({"kind": "auto.arrange_main"}),
                &format!("auto-{seq}-main-record"),
                seq,
                &Outcome::Noop("recorded current main".into()),
                &mut log,
            );
        }
        let excess = log.len().saturating_sub(LOG);
        log.drain(..excess);
        let doc = doc.to_json();
        ensure!(doc.to_string().len() <= MAX_DOC, "the layout is too big");
        atomic_json(&path, &json!({"seq": seq, "doc": doc, "log": log}))?;
        Ok(json!({"seq": seq, "applied": count}))
    }
    /// `layout_auto` for every project, after a command that changed the sessions (add, close,
    /// remove, main, place): the layouts follow at once, with no app running. A project that fails
    /// is left to the next look.
    /// A session of this computer renamed: the cells of every project that show it (a cell may
    /// show another project's session) take the new name, then each project's own look.
    pub fn layout_rename(&self, from: &str, to: &str) {
        let Ok(r) = self.registry() else { return };
        let named = json!(from).to_string();
        for p in &r.projects {
            if self
                .layout_read(&p.id)
                .is_ok_and(|(_, d)| d.is_object() && d.to_string().contains(&named))
            {
                let o = json!({"id": crate::id(), "kind": "auto.rename", "args": {"from": from, "to": to}, "actor": "auto", "device": "owner"});
                let _ = self.layout_apply(&p.id, &[o], true);
            }
        }
        self.layout_auto_all();
    }
    pub fn layout_auto_all(&self) {
        self.settle_mains();
        let Ok(r) = self.registry() else { return };
        for p in &r.projects {
            let _ = self.layout_auto(&p.id, None);
        }
    }
    /// What changed since `have`: `{seq, ops}` (the applied operations in order) while the log
    /// reaches back that far and holds no whole-document write since; else `{seq, doc}`.
    pub fn layout_since(&self, project: &str, have: u64) -> Result<Value> {
        let path = self.layout_path(project)?;
        let stored = read_file(&path);
        let seq = stored["seq"].as_u64().unwrap_or(0);
        if have >= seq && have != 0 {
            return Ok(json!({"seq": seq, "ops": []}));
        }
        let log = stored["log"].as_array().cloned().unwrap_or_default();
        let after: Vec<&Value> = log
            .iter()
            .filter(|e| e["seq"].as_u64().is_some_and(|s| s > have))
            .collect();
        let whole = after.iter().any(|e| e["op"]["kind"] == "layout_put");
        let reaches = after.len() as u64 == seq - have.min(seq) && have != 0;
        if whole || !reaches {
            return Ok(json!({"seq": seq, "doc": stored["doc"]}));
        }
        let ops: Vec<Value> = after
            .into_iter()
            .map(|e| {
                let mut op = e["op"].clone();
                op["seq"] = e["seq"].clone();
                op["result"] = e["result"].clone();
                op
            })
            .collect();
        Ok(json!({"seq": seq, "ops": ops}))
    }
    /// The project's layout: `{seq, doc}`, with the document left out when the caller's `have` is
    /// current. `seq` 0 and no document: nothing has been shared yet.
    pub fn layout_get(&self, project: &str, have: u64) -> Result<Value> {
        let (seq, doc) = self.layout_read(project)?;
        Ok(if seq != 0 && seq == have {
            json!({"seq": seq})
        } else {
            json!({"seq": seq, "doc": doc})
        })
    }
    /// Write the layout when `base` is the sequence the caller saw: `{ok: true, seq}`. Else
    /// `{ok: false, conflict: true, seq, doc}` with what is stored now, for the caller to take or merge.
    /// Only a project's first document is written whole. Later whole documents come from older apps
    /// (newer ones send operations): what differs is applied as that person's operations from
    /// `device` (`old:<address>`), and an answer other than `ok` carries the result to take; from
    /// `OLD_CLIENTS_DATE` (or with `[layout] old_clients = "read-only"`) they are refused.
    pub fn layout_put(&self, project: &str, base: u64, doc: &Value, device: &str) -> Result<Value> {
        ensure!(doc.is_object(), "the layout is a JSON object");
        ensure!(doc.to_string().len() <= MAX_DOC, "the layout is too big");
        let path = self.layout_path(project)?;
        let lock = self.layout_lock(&path)?;
        let v = read_file(&path);
        let (seq, stored) = (v["seq"].as_u64().unwrap_or(0), v["doc"].clone());
        let conflict = |seq: &Value, doc: &Value| json!({"ok": false, "conflict": true, "seq": seq, "doc": doc});
        if seq != base || (seq > 0 && old_clients_read_only()) {
            return Ok(conflict(&json!(seq), &stored));
        }
        if seq > 0 {
            drop(lock);
            // The owner keeps its own bookkeeping of `pctl place` requests.
            let mut put = doc.clone();
            put["applied_places"] = stored["applied_places"].clone();
            // A session closed here that the older app still lists as closed is not shown again by
            // it: its own placing (a `pctl place` it acts on itself) is not the person's.
            let names = |d: &Value| -> HashSet<String> {
                d["closed"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|n| Some(n.as_str()?.to_string()))
                    .collect()
            };
            let out: HashSet<String> = names(&stored).intersection(&names(&put)).cloned().collect();
            let mut taken = put.clone();
            for t in taken["tabs"].as_array_mut().into_iter().flatten() {
                let tree = t["tree"].clone();
                t["tree"] =
                    without(&tree, &out).unwrap_or_else(|| json!({"cell": first_cell(&tree)}));
            }
            let ops: Vec<Value> = ops::diff(&stored, &taken)
                .into_iter()
                .map(|mut o| {
                    o["id"] = json!(uuid::Uuid::new_v4().to_string());
                    o["actor"] = json!("person");
                    o["device"] = json!(device);
                    o["base"] = json!(seq);
                    o
                })
                .collect();
            for some in ops.chunks(MAX_OPS) {
                self.layout_apply(project, some, false)?;
            }
            let now = read_file(&path);
            return Ok(if ops::diff(&now["doc"], &put).is_empty() {
                json!({"ok": true, "seq": now["seq"]})
            } else {
                conflict(&now["seq"], &now["doc"])
            });
        }
        // A project's first document: the `pctl place` requests made before it were for no layout,
        // and the owner acts only on later ones (`layout_auto`); so for `pctl show --open`.
        let mut doc = doc.clone();
        if doc["opens_from"].as_u64().is_none() {
            doc["opens_from"] = json!(crate::now());
        }
        if doc["applied_places"].as_u64().unwrap_or(0) == 0 {
            let name = self
                .registry()?
                .projects
                .into_iter()
                .find(|p| p.id == project || p.name == project)
                .map(|p| p.name)
                .unwrap_or_default();
            let newest = self
                .place_list()
                .into_iter()
                .filter(|q| q.project == name)
                .map(|q| q.seq)
                .max();
            if let Some(n) = newest {
                doc["applied_places"] = json!(n);
            }
        }
        // The log marks a whole-document write: an app behind it takes the document again.
        let mut log = v["log"].as_array().cloned().unwrap_or_default();
        log.push(json!({"seq": seq + 1, "op": {"kind": "layout_put"}}));
        let excess = log.len().saturating_sub(LOG);
        log.drain(..excess);
        atomic_json(&path, &json!({"seq": seq + 1, "doc": doc, "log": log}))?;
        Ok(json!({"ok": true, "seq": seq + 1}))
    }
    /// The sequence of every project's layout by project name, for the `list` answer.
    pub fn layout_seqs(&self) -> Value {
        self.layout_seqs_keyed(false)
    }
    /// The same by project id, which stays when a project is renamed.
    pub fn layout_seqs_by_id(&self) -> Value {
        self.layout_seqs_keyed(true)
    }
    fn layout_seqs_keyed(&self, by_id: bool) -> Value {
        let Ok(r) = self.registry() else {
            return json!({});
        };
        let map: serde_json::Map<String, Value> = r
            .projects
            .iter()
            .filter_map(|p| {
                let b = fs::read(self.state.join("layout").join(format!("{}.json", p.id))).ok()?;
                let v: Value = serde_json::from_slice(&b).ok()?;
                let key = if by_id { &p.id } else { &p.name };
                Some((key.clone(), json!(v["seq"].as_u64()?)))
            })
            .collect();
        Value::Object(map)
    }
}

/// A layout's file: `{seq, doc, log}`, or null when there is none (or it cannot be read).
fn read_file(path: &Path) -> Value {
    fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert_old_clients() -> impl Drop {
        struct Reset(Option<&'static str>);
        impl Drop for Reset {
            fn drop(&mut self) {
                TEST_OLD_CLIENT_CONFIG.with(|value| value.set(self.0));
            }
        }
        Reset(
            TEST_OLD_CLIENT_CONFIG
                .with(|value| value.replace(Some("[layout]\nold_clients = \"convert\"\n"))),
        )
    }

    fn owner() -> (tempfile::TempDir, Core, String) {
        let d = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(d.path()).unwrap();
        fs::create_dir(base.join("p")).unwrap();
        let c = Core::new(base.join("s"), "tmux".into()).unwrap();
        let p = c.register_project("p", &base.join("p")).unwrap();
        for n in ["p-main", "w1"] {
            c.register_agent(&p.id, n, &base.join("p"), vec!["sh".into()], "generic")
                .unwrap();
        }
        (d, c, p.id)
    }
    fn op(id: &str, kind: &str, args: Value, base: u64, device: &str) -> Value {
        json!({"id": id, "kind": kind, "args": args, "actor": "person", "device": device, "base": base})
    }
    #[test]
    fn operations_apply_in_order_once_each_and_an_app_catches_up_from_the_log() {
        let _policy = convert_old_clients();
        let (_d, c, p) = owner();
        let new = op(
            "o1",
            "tab.new",
            json!({"tab": "t1", "name": "notes", "cell": "c1"}),
            0,
            "a",
        );
        let r = c
            .layout_apply(&p, std::slice::from_ref(&new), false)
            .unwrap();
        assert_eq!(
            (r["seq"].clone(), r["results"][0]["outcome"].clone()),
            (json!(1), json!("applied"))
        );
        // Sent again (a reconnect): the first answer, nothing applied twice.
        let again = c.layout_apply(&p, &[new], false).unwrap();
        assert_eq!(again["seq"], 1);
        assert_eq!(again["results"][0], r["results"][0]);
        let rename = op(
            "o2",
            "tab.rename",
            json!({"tab": "t1", "name": "review"}),
            1,
            "a",
        );
        let auto = json!({"id": "o3", "kind": "auto.drop_empty_workers", "actor": "auto"});
        let odd = json!({"id": "o4", "kind": "tab.explode", "args": {}});
        let r = c.layout_apply(&p, &[rename, auto, odd], false).unwrap();
        let outcomes: Vec<&str> = r["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["outcome"].as_str().unwrap())
            .collect();
        assert_eq!(outcomes, ["applied", "refused", "refused"]);
        assert_eq!(r["seq"], 2);
        // An app at seq 1 gets the rename; an app with nothing gets the document.
        let since = c.layout_since(&p, 1).unwrap();
        assert_eq!(since["ops"].as_array().unwrap().len(), 1);
        assert_eq!(since["ops"][0]["kind"], "tab.rename");
        assert!(c.layout_since(&p, 0).unwrap()["doc"]["tabs"].is_array());
        assert_eq!(c.layout_since(&p, 2).unwrap(), json!({"seq": 2, "ops": []}));
        let doc = c.layout_get(&p, 0).unwrap()["doc"].clone();
        assert!(
            doc["tabs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == "review")
        );
        // An older app writes the whole document: what it changed comes as its operations, and the
        // same document again changes nothing.
        let mut older = doc.clone();
        for t in older["tabs"].as_array_mut().unwrap() {
            if t["name"] == "review" {
                t["name"] = json!("notes");
            }
        }
        assert_eq!(
            c.layout_put(&p, 2, &older, "old:10.0.0.5").unwrap(),
            json!({"ok": true, "seq": 3})
        );
        let since = c.layout_since(&p, 2).unwrap();
        assert_eq!(
            (&since["ops"][0]["kind"], &since["ops"][0]["device"]),
            (&json!("tab.rename"), &json!("old:10.0.0.5"))
        );
        assert_eq!(
            c.layout_put(&p, 3, &older, "old:10.0.0.5").unwrap(),
            json!({"ok": true, "seq": 3})
        );
        // Operations go on from there.
        let pin = op(
            "o5",
            "tab.pin",
            json!({"tab": "t1", "pinned": true}),
            3,
            "a",
        );
        assert_eq!(c.layout_apply(&p, &[pin], false).unwrap()["seq"], 4);
        assert_eq!(c.layout_since(&p, 3).unwrap()["ops"][0]["kind"], "tab.pin");
    }
    #[test]
    fn the_later_change_to_a_tab_wins_and_says_whose_it_replaced() {
        let (_d, c, p) = owner();
        let new = op(
            "o1",
            "tab.new",
            json!({"tab": "t1", "name": "notes", "cell": "c1"}),
            0,
            "a",
        );
        c.layout_apply(&p, &[new], false).unwrap();
        let mine = op(
            "o2",
            "tab.rename",
            json!({"tab": "t1", "name": "mine"}),
            1,
            "laptop",
        );
        c.layout_apply(&p, &[mine], false).unwrap();
        // The desk had not seen the laptop's rename.
        let theirs = op(
            "o3",
            "tab.rename",
            json!({"tab": "t1", "name": "theirs"}),
            1,
            "desk",
        );
        let r = c.layout_apply(&p, &[theirs], false).unwrap();
        assert_eq!(r["results"][0]["overrode"]["device"], "laptop");
        // The same device's own earlier change is not "overridden".
        let again = op(
            "o4",
            "tab.rename",
            json!({"tab": "t1", "name": "again"}),
            2,
            "desk",
        );
        let r = c.layout_apply(&p, &[again], false).unwrap();
        assert!(r["results"][0].get("overrode").is_none(), "{r}");
    }
    #[test]
    fn operations_sent_at_once_from_many_processes_are_all_applied_in_one_order() {
        let (_d, c, p) = owner();
        let new = op(
            "seed",
            "tab.new",
            json!({"tab": "t1", "name": "n", "cell": "c1"}),
            0,
            "a",
        );
        c.layout_apply(&p, &[new], false).unwrap();
        std::thread::scope(|s| {
            for t in 0..8 {
                let (c, p) = (&c, &p);
                s.spawn(move || {
                    for i in 0..5 {
                        let o = op(
                            &format!("r{t}-{i}"),
                            "tab.rename",
                            json!({"tab": "t1", "name": format!("{t}-{i}")}),
                            0,
                            "x",
                        );
                        c.layout_apply(p, &[o], false).unwrap();
                    }
                });
            }
        });
        let since = c.layout_since(&p, 1).unwrap();
        assert_eq!(since["seq"], 41, "no operation lost");
        assert_eq!(since["ops"].as_array().unwrap().len(), 40);
    }
    /// A run for each session, as the registry would have it (this test process stands in).
    fn run(c: &Core, name: &str) {
        let mut r = c.registry().unwrap();
        let a = r.agents.iter().find(|a| a.name == name).unwrap().clone();
        let pid = std::process::id().to_string();
        r.runs.push(crate::Run {
            extra: Default::default(),
            id: format!("run-{name}"),
            agent_id: a.id.clone(),
            project_id: a.project_id.clone(),
            server_instance: r.server_instance.clone(),
            session: "$0".into(),
            pane: "%0".into(),
            window: "@0".into(),
            pid: pid.clone(),
            process_start: crate::process_start(&pid).unwrap(),
            started_at: crate::now(),
            running_build: None,
            context_at_start: None,
            context_now: None,
        });
        c.save(&r).unwrap();
    }
    /// Each tab's name and the sessions its cells show.
    fn tabs_of(c: &Core, p: &str) -> Vec<(String, Vec<String>)> {
        fn agents(n: &Value, out: &mut Vec<String>) {
            if n.get("split").is_some() {
                agents(&n["a"], out);
                agents(&n["b"], out);
            } else if let Some(a) = n["agent"].as_str() {
                out.push(a.into());
            }
        }
        let doc = c.layout_get(p, 0).unwrap()["doc"].clone();
        doc["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                let mut a = vec![];
                agents(&t["tree"], &mut a);
                a.sort();
                (t["name"].as_str().unwrap().to_string(), a)
            })
            .collect()
    }

    #[test]
    fn recording_a_correct_main_once_preserves_personal_splits_across_owner_restarts() {
        let (d, c, p) = owner();
        run(&c, "p-main");
        run(&c, "w1");
        let leaf = |name: &str| json!({"cell": format!("c-{name}"), "agent": name, "machine": ""});
        c.layout_put(
            &p,
            0,
            &json!({"tabs": [
            {"id": "main", "name": "main", "pinned": false, "tree": leaf("p-main")},
            {"id": "workers", "name": "workers 1", "pinned": false, "tree": leaf("w1")}
        ], "placed": ["p-main", "w1"]}),
            "seed",
        )
        .unwrap();
        let path = c.layout_path(&p).unwrap();
        let before = read_file(&path);
        let pass = c.layout_auto(&p, None).unwrap();
        assert_eq!(pass["applied"], 0, "recording the main moves no pane");
        let recorded = read_file(&path);
        assert_eq!(recorded["seq"], before["seq"].as_u64().unwrap() + 1);
        assert_eq!(recorded["doc"]["tabs"], before["doc"]["tabs"]);
        let main = c
            .registry()
            .unwrap()
            .project_main(&p)
            .unwrap()
            .unwrap()
            .id
            .clone();
        assert_eq!(recorded["doc"]["main"], main);
        assert_eq!(
            recorded["log"].as_array().unwrap().last().unwrap()["result"]["outcome"],
            "noop"
        );
        let bytes = fs::read(&path).unwrap();
        for _ in 0..3 {
            assert_eq!(c.layout_auto(&p, None).unwrap()["applied"], 0);
            assert_eq!(
                fs::read(&path).unwrap(),
                bytes,
                "idle settles write nothing"
            );
        }
        c.layout_apply(
            &p,
            &[op(
                "personal-split",
                "cell.split",
                json!({"cell": "c-p-main", "down": false, "new": "personal"}),
                recorded["seq"].as_u64().unwrap(),
                "viewer",
            )],
            false,
        )
        .unwrap();
        let split = fs::read(&path).unwrap();
        let restarted =
            Core::new(fs::canonicalize(d.path()).unwrap().join("s"), "tmux".into()).unwrap();
        for owner in [&c, &restarted] {
            for _ in 0..3 {
                assert_eq!(owner.layout_auto(&p, None).unwrap()["applied"], 0);
                assert_eq!(
                    fs::read(&path).unwrap(),
                    split,
                    "the person's split survives"
                );
            }
        }
    }

    #[test]
    fn replay_seq_157_164_repacks_workers_after_release_place_and_prune() {
        let (d, c, p) = owner();
        let root = fs::canonicalize(d.path()).unwrap().join("p");
        for n in [
            "w-a", "w-b", "w-c", "w-x", "w-y", "gone-a", "gone-b", "gone-c",
        ] {
            c.register_agent(&p, n, &root, vec!["sh".into()], "generic")
                .unwrap();
            run(&c, n);
        }
        run(&c, "p-main");
        let leaf = |n: &str| json!({"cell": format!("cell-{n}"), "machine": "", "agent": n, "auto_placed": true});
        let split = |a, b| json!({"split": "right", "ratio": 500, "a": a, "b": b});
        let grid = split(
            split(leaf("w-a"), leaf("gone-a")),
            split(leaf("gone-b"), leaf("gone-c")),
        );
        c.layout_put(
            &p,
            0,
            &json!({"tabs": [
            {"id": "main", "name": "main", "tree": leaf("p-main")},
            {"id": "w1", "name": "workers 1", "tree": grid},
            {"id": "w2", "name": "workers 2", "tree": leaf("w-b")},
            {"id": "w3", "name": "workers 3", "tree": leaf("w-c")}
        ], "placed": ["p-main", "w-a", "w-b", "w-c", "gone-a", "gone-b", "gone-c"]}),
            "",
        )
        .unwrap();
        let apply = |kind: &str, name: &str, label: &str| {
            c.layout_apply(
                &p,
                &[json!({"id": label, "kind": kind, "args": {"agent": name}})],
                true,
            )
            .unwrap();
        };
        // Anonymized seq 157-158: a long-stopped worker is released, then placed after restart.
        let mut r = c.registry().unwrap();
        r.runs.retain(|run| run.id != "run-gone-a");
        c.save(&r).unwrap();
        apply("auto.release", "gone-a", "seq-157");
        run(&c, "gone-a");
        apply("auto.place", "gone-a", "seq-158");
        apply("auto.place", "w-x", "seq-159");
        apply("auto.place", "w-y", "seq-161");
        let mut r = c.registry().unwrap();
        let gone: HashSet<_> = r
            .agents
            .iter()
            .filter(|a| a.name.starts_with("gone-"))
            .map(|a| a.id.clone())
            .collect();
        r.agents.retain(|a| !gone.contains(&a.id));
        r.runs.retain(|run| !gone.contains(&run.agent_id));
        c.save(&r).unwrap();
        for (i, name) in ["gone-a", "gone-b", "gone-c"].into_iter().enumerate() {
            apply("auto.prune", name, &format!("seq-{}", 162 + i));
        }
        assert_eq!(
            tabs_of(&c, &p)
                .iter()
                .skip(1)
                .map(|(_, a)| a.len())
                .collect::<Vec<_>>(),
            [1, 3, 1]
        );
        c.layout_auto(&p, None).unwrap();
        assert_eq!(
            tabs_of(&c, &p),
            [
                ("main".into(), vec!["p-main".into()]),
                (
                    "workers 1".into(),
                    vec!["w-a".into(), "w-b".into(), "w-c".into(), "w-x".into()]
                ),
                ("workers 2".into(), vec!["w-y".into()])
            ]
        );
        let seq = c.layout_get(&p, 0).unwrap()["seq"].clone();
        assert_eq!(c.layout_auto(&p, None).unwrap()["applied"], 0);
        assert_eq!(
            c.layout_get(&p, 0).unwrap()["seq"],
            seq,
            "a tidy layout must not churn"
        );
    }

    #[test]
    fn pruning_the_focused_cell_keeps_its_whole_viewed_tab_out_of_tidy() {
        let (root, c, p) = owner();
        c.register_agent(
            &p,
            "w2",
            &fs::canonicalize(root.path()).unwrap().join("p"),
            vec!["sh".into()],
            "generic",
        )
        .unwrap();
        let leaf = |name: &str| json!({"agent": name, "cell": format!("c-{name}"), "machine": "", "auto_placed": true});
        c.layout_put(&p, 0, &json!({"tabs": [
            {"id": "main", "name": "main", "tree": leaf("p-main")},
            {"id": "one", "name": "workers 1", "tree": {"split": "right", "a": leaf("gone"), "b": leaf("w1")}},
            {"id": "two", "name": "workers 2", "tree": leaf("w2")}
        ], "placed": ["p-main", "gone", "w1", "w2"]}), "seed").unwrap();
        c.set_app_focus(
            Some(&json!({"app": "viewer", "project": "p", "tab": "one", "cell": "c-gone"})),
            "",
        )
        .unwrap();
        c.layout_auto(&p, None).unwrap();
        assert_eq!(
            tabs_of(&c, &p),
            [
                ("main".into(), vec!["p-main".into()]),
                ("workers 1".into(), vec!["w1".into()]),
                ("workers 2".into(), vec!["w2".into()])
            ]
        );
        c.set_app_focus(None, "").unwrap();
        c.layout_auto(&p, None).unwrap();
        assert_eq!(tabs_of(&c, &p).len(), 2, "pack after the person leaves");
    }
    #[test]
    fn an_arranger_pass_releases_stopped_cells_before_placing_new_workers() {
        let (d, c, p) = owner();
        let root = fs::canonicalize(d.path()).unwrap().join("p");
        for n in ["new-worker", "stopped-worker", "w-a", "w-b", "w-c"] {
            c.register_agent(&p, n, &root, vec!["sh".into()], "generic")
                .unwrap();
            if n != "stopped-worker" {
                run(&c, n);
            }
        }
        run(&c, "p-main");
        let leaf = |n: &str| json!({"cell": format!("cell-{n}"), "machine": "", "agent": n});
        let split = |a, b| json!({"split": "right", "ratio": 500, "a": a, "b": b});
        c.layout_put(&p, 0, &json!({"tabs": [
            {"id": "main", "name": "main", "tree": leaf("p-main")},
            {"id": "workers", "name": "workers 1", "tree": split(split(leaf("stopped-worker"), leaf("w-a")), split(leaf("w-b"), leaf("w-c")))}
        ], "placed": ["p-main", "stopped-worker", "w-a", "w-b", "w-c"]}), "").unwrap();
        let mut wait = AutoWait::default();
        wait.since.insert(
            format!("{p}/stop/stopped-worker"),
            Instant::now() - STOP_WAIT,
        );
        wait.since
            .insert(format!("{p}/new/new-worker"), Instant::now() - NEW_WAIT);
        let start = c.layout_get(&p, 0).unwrap()["seq"].as_u64().unwrap();
        c.layout_auto(&p, Some(&mut wait)).unwrap();
        let changes = c.layout_since(&p, start).unwrap();
        let ops = changes["ops"].as_array().unwrap();
        let release = ops
            .iter()
            .position(|o| o["kind"] == "auto.release")
            .unwrap();
        let place = ops
            .iter()
            .position(|o| o["kind"] == "auto.place" && o["args"]["agent"] == "new-worker")
            .unwrap();
        assert!(
            release < place,
            "new workers took room before stopped cells were pruned: {changes}"
        );
    }
    #[test]
    fn the_owner_places_by_role_once_and_a_look_with_nothing_to_do_writes_nothing() {
        let (d, c, p) = owner();
        let base = fs::canonicalize(d.path()).unwrap();
        for n in ["w2", "w3", "w4", "w5"] {
            c.register_agent(&p, n, &base.join("p"), vec!["sh".into()], "generic")
                .unwrap();
        }
        for n in ["p-main", "w1", "w2", "w3", "w4", "w5"] {
            run(&c, n);
        }
        // No document yet: the first app makes it.
        assert_eq!(c.layout_auto(&p, None).unwrap()["applied"], 0);
        c.layout_put(&p, 0, &json!({"tabs": [{"id": "t0", "name": "main", "pinned": false, "tree": {"cell": "c0"}}]}), "")
            .unwrap();
        let first = c.layout_auto(&p, None).unwrap();
        assert!(first["applied"].as_u64().unwrap() >= 6, "{first}");
        assert_eq!(
            tabs_of(&c, &p),
            [
                ("main".to_string(), vec!["p-main".to_string()]),
                (
                    "workers 1".to_string(),
                    vec!["w1".into(), "w2".into(), "w3".into(), "w4".into()]
                ),
                ("workers 2".to_string(), vec!["w5".to_string()]),
            ]
        );
        let seq = first["seq"].as_u64().unwrap();
        assert_eq!(
            c.layout_auto(&p, None).unwrap(),
            json!({"seq": seq, "applied": 0})
        );
        // Each change is in the log as the owner's.
        let since = c.layout_since(&p, 1).unwrap();
        assert!(
            since["ops"]
                .as_array()
                .unwrap()
                .iter()
                .all(|o| o["actor"] == "auto")
        );
    }
    #[test]
    fn the_owner_prunes_only_what_this_computer_no_longer_has() {
        let (d, c, p) = owner();
        let base = fs::canonicalize(d.path()).unwrap();
        let q = c.register_project("q", &base.join("p")).unwrap();
        c.register_agent(&q.id, "q-a", &base.join("p"), vec!["sh".into()], "generic")
            .unwrap();
        c.layout_put(&p, 0, &json!({"tabs": [{"id": "t0", "name": "main", "pinned": false, "tree": {"cell": "c0"}}]}), "")
            .unwrap();
        // The person shows another project's session (and one that is gone) in this project.
        let show = |id: &str, who: &str, cell: &str| {
            let tree = json!({"split": "right", "ratio": 500, "a": {"cell": "c0"}, "b": {"cell": cell, "agent": who}});
            [
                op(
                    id,
                    "tab.set",
                    json!({"tab": "t0", "name": "main", "tree": tree}),
                    0,
                    "a",
                ),
                op(&format!("{id}m"), "marks", json!({"placed": [who]}), 0, "a"),
            ]
        };
        c.layout_apply(&p, &show("s1", "q-a", "c1"), false).unwrap();
        c.layout_auto(&p, None).unwrap();
        assert!(
            tabs_of(&c, &p)
                .iter()
                .any(|(_, a)| a.contains(&"q-a".to_string()))
        );
        c.layout_apply(&p, &show("s2", "nobody", "c2"), false)
            .unwrap();
        c.layout_auto(&p, None).unwrap();
        let all: Vec<String> = tabs_of(&c, &p).into_iter().flat_map(|(_, a)| a).collect();
        assert!(!all.contains(&"nobody".to_string()), "{all:?}");
    }
    #[test]
    fn the_owner_releases_a_stopped_cell_only_after_the_wait_and_places_a_lost_one_after_its_own() {
        let (_d, c, p) = owner();
        for n in ["p-main", "w1"] {
            run(&c, n);
        }
        c.layout_put(&p, 0, &json!({"tabs": [{"id": "t0", "name": "main", "pinned": false, "tree": {"cell": "c0"}}]}), "")
            .unwrap();
        let mut wait = AutoWait::default();
        let age = |w: &mut AutoWait, by: Duration| {
            for t in w.since.values_mut() {
                *t = Instant::now() - by;
            }
        };
        // New sessions wait for the cell of an app that started them, then are placed by role.
        c.layout_auto(&p, Some(&mut wait)).unwrap();
        let first: Vec<String> = tabs_of(&c, &p).into_iter().flat_map(|(_, a)| a).collect();
        assert_eq!(
            first,
            ["p-main"],
            "the main appears at once; workers still wait"
        );
        age(&mut wait, NEW_WAIT);
        c.layout_auto(&p, Some(&mut wait)).unwrap();
        assert!(
            tabs_of(&c, &p)
                .iter()
                .any(|(_, a)| a.contains(&"w1".to_string()))
        );
        // w1 stops: its cell stays until the wait is over (a restart passes through stopped).
        let mut r = c.registry().unwrap();
        r.runs.retain(|x| x.id != "run-w1");
        c.save(&r).unwrap();
        assert_eq!(c.layout_auto(&p, Some(&mut wait)).unwrap()["applied"], 0);
        assert!(
            tabs_of(&c, &p)
                .iter()
                .any(|(_, a)| a.contains(&"w1".to_string()))
        );
        age(&mut wait, STOP_WAIT);
        assert!(
            c.layout_auto(&p, Some(&mut wait)).unwrap()["applied"]
                .as_u64()
                .unwrap()
                >= 1
        );
        assert!(
            !tabs_of(&c, &p)
                .iter()
                .any(|(_, a)| a.contains(&"w1".to_string()))
        );
        // Running again: placed by role (it was released, so it is new again).
        run(&c, "w1");
        c.layout_auto(&p, Some(&mut wait)).unwrap();
        age(&mut wait, NEW_WAIT);
        c.layout_auto(&p, Some(&mut wait)).unwrap();
        assert!(
            tabs_of(&c, &p)
                .iter()
                .any(|(n, a)| n == "workers 1" && a.contains(&"w1".to_string()))
        );
        // An app takes w1's cell out without (yet) saying the person closed it: placed again only
        // after the wait, and never once it is closed.
        let doc = c.layout_get(&p, 0).unwrap()["doc"].clone();
        let wt = doc["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "workers 1")
            .unwrap()["id"]
            .clone();
        let gone = json!({"id": "x1", "kind": "tab.close", "args": {"tab": wt}, "actor": "person", "device": "a"});
        c.layout_apply(&p, &[gone], false).unwrap();
        let unclose = json!({"id": "x2", "kind": "marks", "args": {"unclosed": ["w1"]}, "actor": "person", "device": "a"});
        c.layout_apply(&p, &[unclose], false).unwrap();
        assert_eq!(
            c.layout_auto(&p, Some(&mut wait)).unwrap()["applied"],
            0,
            "not at once"
        );
        age(&mut wait, LOST_WAIT);
        assert!(
            c.layout_auto(&p, Some(&mut wait)).unwrap()["applied"]
                .as_u64()
                .unwrap()
                >= 1
        );
        assert!(
            tabs_of(&c, &p)
                .iter()
                .any(|(_, a)| a.contains(&"w1".to_string()))
        );
    }
    #[test]
    fn an_older_apps_write_does_not_show_again_a_session_closed_here_unless_it_reopened_it() {
        let _policy = convert_old_clients();
        let (_d, c, p) = owner();
        let leaf = |cell: &str, who: &str| json!({"cell": cell, "machine": "", "agent": who});
        let doc = |tree: Value, closed: Value| json!({"tabs": [{"id": "t0", "name": "main", "pinned": false, "tree": tree}], "placed": ["p-main"], "closed": closed});
        c.layout_put(&p, 0, &doc(leaf("c0", "p-main"), json!(["w1"])), "")
            .unwrap();
        // The older app acts on an agent's `pctl place w1 --beside` itself: w1 beside the main, but
        // its own record still says the person closed w1.
        let beside = json!({"split": "right", "ratio": 500, "a": leaf("c0", "p-main"), "b": leaf("c1", "w1")});
        let r = c
            .layout_put(&p, 1, &doc(beside.clone(), json!(["w1"])), "old:10.0.0.1")
            .unwrap();
        assert_eq!(r["conflict"], true, "{r}");
        assert_eq!(
            tabs_of(&c, &p),
            [("main".to_string(), vec!["p-main".to_string()])]
        );
        // The person shows w1 on the older app (it is no longer closed there): it is shown.
        let seq = r["seq"].as_u64().unwrap();
        let r = c
            .layout_put(
                &p,
                seq,
                &{
                    let mut d = doc(beside, json!([]));
                    d["placed"] = json!(["p-main", "w1"]);
                    d
                },
                "old:10.0.0.1",
            )
            .unwrap();
        assert_eq!(r["ok"], true, "{r}");
        assert!(tabs_of(&c, &p)[0].1.contains(&"w1".to_string()));
    }
    #[test]
    fn older_apps_writes_are_refused_from_the_date_unless_the_config_says() {
        let day = OLD_CLIENTS_READ_ONLY_FROM;
        assert!(!read_only_in("", day - 1));
        assert!(read_only_in("", day));
        assert!(!read_only_in("[layout]\nold_clients = \"convert\"\n", day));
        assert!(read_only_in(
            "[layout]\nold_clients = \"read-only\"\n",
            day - 1
        ));
    }
    #[test]
    fn one_writer_wins_by_sequence_and_a_late_one_gets_what_is_stored() {
        let _policy = convert_old_clients();
        let d = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(d.path()).unwrap();
        fs::create_dir(base.join("p")).unwrap();
        let c = Core::new(base.join("s"), "tmux".into()).unwrap();
        c.register_project("p", &base.join("p")).unwrap();
        assert_eq!(
            c.layout_get("p", 0).unwrap(),
            json!({"seq": 0, "doc": null})
        );
        let tab =
            |name: &str| json!({"id": "t1", "name": name, "pinned": false, "tree": {"cell": "c1"}});
        let a = json!({"tabs": [tab("main")]});
        assert_eq!(
            c.layout_put("p", 0, &a, "").unwrap(),
            json!({"ok": true, "seq": 1})
        );
        // A second writer that saw nothing is told what is there.
        let mut late = c.layout_put("p", 0, &json!({"tabs": []}), "").unwrap();
        assert_eq!(late["conflict"], true);
        // The first document says from when `pctl show --open` asks are its own.
        assert!(late["doc"]["opens_from"].as_u64().is_some(), "{late}");
        late["doc"].as_object_mut().unwrap().remove("opens_from");
        assert_eq!(
            (late["seq"].clone(), late["doc"].clone()),
            (json!(1), a.clone())
        );
        let b = json!({"tabs": [tab("notes")]});
        assert_eq!(c.layout_put("p", 1, &b, "old:").unwrap()["seq"], 2);
        // Asking with the current sequence returns no document.
        assert_eq!(c.layout_get("p", 2).unwrap(), json!({"seq": 2}));
        assert_eq!(
            c.layout_get("p", 1).unwrap()["doc"]["tabs"][0]["name"],
            "notes"
        );
        assert_eq!(c.layout_seqs(), json!({"p": 2}));
        assert!(
            c.layout_put("p", 2, &json!([1]), "old:").is_err(),
            "not an object"
        );
        assert!(c.layout_get("nobody", 0).is_err());
    }
    #[test]
    fn a_renamed_session_keeps_its_cells_here_and_in_another_project() {
        let (d, c, p) = owner();
        let base = fs::canonicalize(d.path()).unwrap();
        let q = c.register_project("q", &base.join("p")).unwrap();
        for n in ["p-main", "w1"] {
            run(&c, n);
        }
        c.layout_put(&p, 0, &json!({"tabs": [{"id": "t0", "name": "main", "pinned": false, "tree": {"cell": "c0"}}]}), "")
            .unwrap();
        c.layout_auto(&p, None).unwrap();
        let before = tabs_of(&c, &p);
        // Another project shows w1 in a cell of its own.
        c.layout_put(&q.id, 0, &json!({"tabs": [{"id": "t0", "name": "main", "pinned": false, "tree": {"cell": "c0", "machine": "", "agent": "w1"}}]}), "")
            .unwrap();
        let w1 = c
            .registry()
            .unwrap()
            .agents
            .iter()
            .find(|a| a.name == "w1")
            .unwrap()
            .id
            .clone();
        // The registry first, as a look in between sees it: the same cell, not pruned, not placed again.
        c.rename_agent(&w1, "w1", "w9").unwrap();
        c.layout_auto(&p, None).unwrap();
        let renamed = |v: &[(String, Vec<String>)]| -> Vec<(String, Vec<String>)> {
            v.iter()
                .map(|(t, a)| (t.clone(), a.iter().map(|x| x.replace("w1", "w9")).collect()))
                .collect()
        };
        assert_eq!(tabs_of(&c, &p), renamed(&before));
        let doc = c.layout_get(&p, 0).unwrap()["doc"].clone();
        assert_eq!(doc["agent_ids"]["w9"], json!(w1), "{doc}");
        assert!(doc["agent_ids"].get("w1").is_none());
        c.layout_rename("w1", "w9");
        assert_eq!(tabs_of(&c, &p), renamed(&before), "nothing more to do");
        assert_eq!(
            tabs_of(&c, &q.id),
            [("main".to_string(), vec!["w9".to_string()])]
        );
    }
}
