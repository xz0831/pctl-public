//! `pctl web`: a small phone page over HTTP that lists sessions, shows one session's screen and
//! types a line into it. It runs only when started. It listens only on loopback or a Tailscale
//! address, and API calls need a session cookie or the bearer token from a 0600 file. Input goes through
//! `session_prompt`, so a session waiting for a human decision refuses it.
mod devices;
pub mod docs;
mod login_codes;
pub(crate) mod mobile;
pub(crate) mod prompt_receipts;
pub mod qr;
mod tailnet;
mod wide;
use crate::Core;
use crate::action::{Action, Actor, do_action};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicU64, AtomicUsize, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

const PAGE: &str = include_str!("web/index.html");
const SCRIPT: &str = include_str!("web/app.js");
const STYLE: &str = include_str!("web/app.css");
const MAX_HEAD: u64 = 16 * 1024;
const MAX_BODY: usize = 80 * 1024; // a 64 KiB prompt plus JSON escaping
const MAX_UPLOAD_BODY: usize = crate::bridge::MAX_UPLOAD.div_ceil(3) * 4 + 16 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// A new connection takes a handler only once its first byte has arrived. It waits this long for
/// it, on a thread of its own, so a phone's idle or speculative sockets never leave the eight
/// handlers busy; a request head keeps `REQUEST_TIMEOUT`.
const FIRST_BYTE: Duration = Duration::from_secs(2);
/// Connections waiting for their first byte; past this a new one is closed at once.
const WAITERS: usize = 256;
/// A request that finds every handler busy waits this long for one (a page loads several files at
/// once while other pages poll) before it is turned away; it stays one of the `WAITERS` meanwhile.
const BUSY_WAIT: Duration = Duration::from_secs(2);
const IDLE_TIMEOUT: Duration = Duration::from_secs(12 * 60 * 60);
const HANDLERS: usize = 8;
const MAX_SESSIONS: usize = 1024;
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; manifest-src 'self'; \
                   base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

#[derive(Default)]
struct Updates {
    state: Mutex<UpdateState>,
    devices: Arc<devices::Streams>,
    catalog_sequence: AtomicU64,
    catalog_epoch: OnceLock<String>,
}
#[derive(Default)]
struct UpdateState {
    pages: std::collections::VecDeque<std::sync::Weak<UpdatePage>>,
    wake: Option<mpsc::Sender<UpdateWake>>,
}
#[derive(PartialEq, Eq)]
struct UpdateTarget {
    agent: String,
    run: String,
    frames: bool,
}
struct UpdatePage {
    id: String,
    socket: Arc<TcpStream>,
    device: String,
    catalogs: bool,
    target: Mutex<UpdateTarget>,
    pending: Mutex<UpdatePending>,
    ready: std::sync::Condvar,
}
#[derive(Default)]
struct UpdatePending {
    changes: HashMap<&'static str, std::collections::HashSet<String>>,
    frame: Option<Arc<UpdateFrame>>,
    catalogs: HashMap<&'static str, Arc<UpdateCatalog>>,
    closed: bool,
    revoked: bool,
    want_frame: bool,
}
struct UpdateFrame {
    agent: String,
    run: String,
    wire: String,
}
struct UpdateCatalog {
    wire: String,
}
impl UpdateCatalog {
    fn new(kind: &str, value: &Value, version: &str) -> Self {
        Self {
            wire: format!(
                "event: catalog\ndata: {}\n\n",
                json!({"kind":kind,"version":version,"value":value})
            ),
        }
    }
}
enum UpdateWake {
    Pane(String),
    Catalog,
    Read(&'static str),
    Pages,
}
struct UpdatePane {
    agent: String,
    run: String,
    harness: String,
    status: String,
    text: String,
    next: Instant,
    gap: Duration,
    dialog: Option<String>,
}
type Stamp = Option<(std::time::SystemTime, u64)>;
fn stamp(path: &Path) -> Stamp {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| Some((m.modified().ok()?, m.len())))
}
fn session_catalog(sessions: &[Value]) -> Value {
    sessions
        .iter()
        .map(|s| json!({"name": s["name"], "agent_id":s["agent_id"], "run_id":s["run_id"], "conversation":s["conversation"], "cwd":s["cwd"], "project": s["project"], "harness": s["harness"], "status": s["status"], "branch": s["branch"], "stalled": s["tell_stalled"], "delivery_error":s["tell_delivery_error"], "queue": s["tell_queue"], "project_main":s["project_main"], "viewer":s["viewer"]}))
        .collect()
}
fn catalog_changed(previous: &mut Option<Value>, next: Value) -> bool {
    if previous.as_ref() == Some(&next) {
        false
    } else {
        *previous = Some(next);
        true
    }
}
impl Updates {
    fn catalog_version(&self) -> String {
        let sequence = self.catalog_sequence.fetch_add(1, Ordering::Relaxed);
        format!("{}:{sequence}", self.catalog_epoch.get_or_init(secret))
    }
    fn catalog_read(&self, kind: &'static str) {
        if let Some(wake) = &self.state.lock().unwrap_or_else(|e| e.into_inner()).wake {
            let _ = wake.send(UpdateWake::Read(kind));
        }
    }
    fn publish_catalog(&self, kind: &'static str, value: &Value, version: &str) {
        let frame = Arc::new(UpdateCatalog::new(kind, value, version));
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for page in state.pages.iter().filter_map(std::sync::Weak::upgrade) {
            let mut pending = page.pending.lock().unwrap_or_else(|e| e.into_inner());
            if pending.closed {
                continue;
            }
            if !page.catalogs {
                continue;
            }
            pending.catalogs.insert(kind, frame.clone());
            page.ready.notify_one();
        }
    }
    fn open(
        self: &Arc<Self>,
        core: &Core,
        s: &TcpStream,
        device: &str,
        target: UpdateTarget,
        catalogs: bool,
    ) -> Result<()> {
        let mut out = s.try_clone()?;
        out.set_write_timeout(Some(Duration::from_secs(5)))?;
        out.set_nodelay(true)?;
        let page = Arc::new(UpdatePage {
            id: secret(),
            socket: Arc::new(s.try_clone()?),
            device: device.into(),
            catalogs,
            pending: Mutex::new(UpdatePending {
                changes: [("resync", Default::default())].into_iter().collect(),
                want_frame: target.frames,
                ..Default::default()
            }),
            target: Mutex::new(target),
            ready: std::sync::Condvar::new(),
        });
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.pages.retain(|p| p.strong_count() > 0);
            if state.pages.len() >= 64
                && let Some(old) = state.pages.pop_front().and_then(|p| p.upgrade())
            {
                old.pending.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
                old.ready.notify_one();
            }
            state.pages.push_back(Arc::downgrade(&page));
            if let Some(wake) = &state.wake {
                let _ = wake.send(UpdateWake::Pages);
            } else {
                let (tx, rx) = mpsc::channel();
                state.wake = Some(tx.clone());
                let (updates, core) = (self.clone(), core.clone());
                std::thread::spawn(move || updates.follow(&core, tx, rx));
            }
        }
        let revoked = Arc::downgrade(&page);
        self.devices.watch(core, device, &page.socket, move || {
            if let Some(page) = revoked.upgrade() {
                let mut pending = page.pending.lock().unwrap_or_else(|e| e.into_inner());
                pending.closed = true;
                pending.revoked = true;
                pending.frame = None;
                pending.catalogs.clear();
                pending.changes.clear();
                page.ready.notify_one();
            }
        });
        out.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Accel-Buffering: no\r\nConnection: close\r\n\r\n")?;
        let updates = self.clone();
        std::thread::spawn(move || {
            let mut beat = Instant::now();
            loop {
                let pending = page.pending.lock().unwrap_or_else(|e| e.into_inner());
                let (mut pending, _) = page
                    .ready
                    .wait_timeout_while(
                        pending,
                        Duration::from_secs(15).saturating_sub(beat.elapsed()),
                        |p| {
                            !p.closed
                                && p.changes.is_empty()
                                && p.frame.is_none()
                                && p.catalogs.is_empty()
                        },
                    )
                    .unwrap_or_else(|e| e.into_inner());
                if pending.closed {
                    if !pending.revoked {
                        let _ = out.write_all(b"event: evicted\ndata: {}\n\n");
                    }
                    break;
                }
                let changes = std::mem::take(&mut pending.changes);
                let frame = pending.frame.take();
                let catalogs = std::mem::take(&mut pending.catalogs);
                drop(pending);
                let write = (|| -> std::io::Result<()> {
                    if !changes.is_empty() {
                        let wire = format!(
                            "event: updates\ndata: {}\n\n",
                            json!({"page":page.id,"changes":changes,"catalogs":true,"catalog_epoch":updates.catalog_epoch.get_or_init(secret)})
                        );
                        out.write_all(wire.as_bytes())?;
                    }
                    if let Some(frame) = frame {
                        out.write_all(frame.wire.as_bytes())?;
                    }
                    for frame in catalogs.values() {
                        out.write_all(frame.wire.as_bytes())?;
                    }
                    if beat.elapsed() >= Duration::from_secs(15) {
                        out.write_all(b"event: ping\ndata: {}\n\n")?;
                        beat = Instant::now();
                    }
                    out.flush()
                })();
                if write.is_err() {
                    break;
                }
            }
            page.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .closed = true;
            drop(page);
            if let Some(wake) = &updates.state.lock().unwrap_or_else(|e| e.into_inner()).wake {
                let _ = wake.send(UpdateWake::Pages);
            }
        });
        Ok(())
    }
    fn target(&self, device: &str, value: &Value) -> Result<Value> {
        let id = value["page"].as_str().context("missing page")?;
        let page = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pages
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .find(|p| p.id == id)
            .context("stream unavailable")?;
        ensure!(page.device == device, "stream unavailable");
        let agent = value["agent"].as_str().context("missing agent")?;
        let run = value["run"].as_str().context("missing run")?;
        ensure!(agent.len() <= 128 && run.len() <= 128, "invalid target");
        {
            let mut target = page.target.lock().unwrap_or_else(|e| e.into_inner());
            let mut pending = page.pending.lock().unwrap_or_else(|e| e.into_inner());
            ensure!(!pending.closed, "stream unavailable");
            let next = UpdateTarget {
                agent: agent.into(),
                run: run.into(),
                frames: value["frames"].as_bool().unwrap_or(false) && !agent.is_empty(),
            };
            if *target == next {
                return Ok(json!({}));
            }
            pending.frame = None;
            pending.want_frame = next.frames;
            *target = next;
        }
        if let Some(wake) = &self.state.lock().unwrap_or_else(|e| e.into_inner()).wake {
            let _ = wake.send(UpdateWake::Pages);
        }
        Ok(json!({}))
    }
    fn publish(&self, kind: &'static str, agents: &[String], frame: Option<Arc<UpdateFrame>>) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for page in state.pages.iter().filter_map(std::sync::Weak::upgrade) {
            let target = page.target.lock().unwrap_or_else(|e| e.into_inner());
            let mut pending = page.pending.lock().unwrap_or_else(|e| e.into_inner());
            if pending.closed {
                continue;
            }
            if kind == "legacy-catalog" && page.catalogs
                || kind == "modern-state" && !page.catalogs
                || matches!(kind, "state" | "modern-state")
                    && page.catalogs
                    && !agents.iter().any(|a| a == &target.agent)
            {
                continue;
            }
            if let Some(frame) = &frame {
                if !target.frames || frame.agent != target.agent || frame.run != target.run {
                    continue;
                }
                pending.frame = Some(frame.clone());
                pending.want_frame = false;
            } else {
                if kind == "conversation" && !agents.iter().any(|a| a == &target.agent) {
                    continue;
                }
                pending
                    .changes
                    .entry(match kind {
                        "modern-state" => "state",
                        "legacy-catalog" => "catalog",
                        _ => kind,
                    })
                    .or_default()
                    .extend(agents.iter().cloned());
            }
            page.ready.notify_one();
        }
    }
    fn interested(&self, agent: &str, run: &str) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pages
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .any(|p| {
                let target = p.target.lock().unwrap_or_else(|e| e.into_inner());
                target.frames
                    && target.agent == agent
                    && target.run == run
                    && !p.pending.lock().unwrap_or_else(|e| e.into_inner()).closed
            })
    }
    fn needs_frame(&self, agent: &str, run: &str) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pages
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .any(|p| {
                let target = p.target.lock().unwrap_or_else(|e| e.into_inner());
                target.frames && target.agent == agent && target.run == run && {
                    let pending = p.pending.lock().unwrap_or_else(|e| e.into_inner());
                    !pending.closed && pending.want_frame
                }
            })
    }
    fn follow(&self, core: &Core, tx: mpsc::Sender<UpdateWake>, rx: mpsc::Receiver<UpdateWake>) {
        let control = crate::control::Control::new(core);
        let wrote = tx.clone();
        control.on_dirty(Arc::new(move |pane| {
            let _ = wrote.send(UpdateWake::Pane(pane.into()));
        }));
        let changed = tx.clone();
        control.on_status(
            Arc::new(|_| {}),
            Arc::new(move || {
                let _ = changed.send(UpdateWake::Catalog);
            }),
        );
        let mut panes: HashMap<String, UpdatePane> = HashMap::new();
        let mut due: std::collections::HashSet<String> = Default::default();
        let mut registry = None;
        let mut profiles = vec![];
        let mut inputs = None;
        let mut files = [None; 2];
        let mut paths: Vec<std::path::PathBuf> = vec![];
        let mut transcripts: Vec<Stamp> = vec![];
        let mut path_agents: Vec<Vec<String>> = vec![];
        let mut discovery = Instant::now();
        let mut discover_gap = Duration::from_secs(2);
        let mut metadata = Instant::now();
        let mut metadata_gap = Duration::from_millis(250);
        let mut covered = false;
        let mut catalog_notice = false;
        let mut legacy_notice = false;
        let mut session_states: HashMap<String, Value> = HashMap::new();
        let mut sessions_view = None;
        let mut projects_view = None;
        let mut documents_view = None;
        let mut catalog_reads = std::collections::HashSet::new();
        let mut retry_sessions = false;
        let mut project_roots = Vec::new();
        let mut project_presence = Vec::new();
        let mut first = None;
        loop {
            let modern_pages = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.pages.retain(|p| {
                    p.upgrade().is_some_and(|p| {
                        !p.pending.lock().unwrap_or_else(|e| e.into_inner()).closed
                    })
                });
                if state.pages.is_empty() {
                    state.wake = None;
                    break;
                }
                state
                    .pages
                    .iter()
                    .filter_map(std::sync::Weak::upgrade)
                    .any(|p| p.catalogs)
            };
            for wake in first.take().into_iter().chain(rx.try_iter()) {
                match wake {
                    UpdateWake::Pane(pane) => {
                        due.insert(pane);
                    }
                    UpdateWake::Catalog => {
                        catalog_notice = true;
                        legacy_notice = true;
                    }
                    UpdateWake::Read(kind) => {
                        catalog_reads.insert(kind);
                    }
                    UpdateWake::Pages => {
                        for (pane, p) in &mut panes {
                            if self.needs_frame(&p.agent, &p.run) {
                                p.next = p.next.min(Instant::now() + Duration::from_millis(250));
                                due.insert(pane.clone());
                            }
                        }
                    }
                }
            }
            let now = Instant::now();
            if now >= metadata || catalog_notice || !catalog_reads.is_empty() {
                let mut changed = false;
                let current = stamp(&core.state.join("registry.json"));
                let registry_changed = current != registry;
                let signature = crate::bridge::inputs_signature(core);
                let input_changed = inputs.replace(signature) != Some(signature);
                let sessions_version = self.catalog_version();
                let recovering = retry_sessions;
                let read_sessions = if input_changed
                    || registry_changed
                    || catalog_notice
                    || retry_sessions
                    || catalog_reads.contains("sessions")
                {
                    match core.session_list() {
                        Ok(sessions) => {
                            retry_sessions = false;
                            Some(sessions)
                        }
                        Err(_) => {
                            if !retry_sessions {
                                self.publish("catalog", &[], None);
                            }
                            retry_sessions = true;
                            None
                        }
                    }
                } else {
                    None
                };
                let sessions = read_sessions.as_deref().unwrap_or_default();
                let mut changed_agents = vec![];
                for session in sessions {
                    let Some(id) = session["agent_id"].as_str() else {
                        continue;
                    };
                    let state = json!([
                        session["name"],
                        session["status"],
                        session["run_id"],
                        session["conversation"],
                        session["harness"],
                        session["tell_queue"],
                        session["tell_delivery_error"]
                    ]);
                    if let Some(pane) = panes.values_mut().find(|p| p.agent == id)
                        && let Some(harness) = session["foreground"]["harness"]
                            .as_str()
                            .filter(|h| !matches!(*h, "" | "none" | "bash"))
                            .or_else(|| session["harness"].as_str())
                    {
                        pane.harness = harness.to_owned();
                    }
                    if session_states.insert(id.into(), state.clone()).as_ref() != Some(&state) {
                        changed_agents.push(id.to_owned());
                    }
                }
                if !changed_agents.is_empty() {
                    self.publish(
                        if input_changed || registry_changed || legacy_notice || recovering {
                            "state"
                        } else {
                            "modern-state"
                        },
                        &changed_agents,
                        None,
                    );
                }
                if read_sessions.is_some() {
                    if recovering {
                        self.publish("legacy-catalog", &[], None);
                    }
                    session_states.retain(|id, _| sessions.iter().any(|s| s["agent_id"] == *id));
                    let changed = catalog_changed(&mut sessions_view, session_catalog(sessions));
                    if let Some(view) = sessions_view
                        .as_ref()
                        .filter(|_| changed || catalog_reads.contains("sessions"))
                    {
                        self.publish_catalog("sessions", view, &sessions_version);
                    }
                }
                if current != registry || !covered {
                    let new_registry = current != registry;
                    if let Ok(r) = core.registry() {
                        if new_registry {
                            profiles = r.agents.clone();
                            project_roots = r
                                .projects
                                .iter()
                                .map(|p| std::path::PathBuf::from(&p.root))
                                .collect();
                            let mut keep = std::collections::HashSet::new();
                            for run in &r.runs {
                                let Some(agent) = r.agents.iter().find(|a| a.id == run.agent_id)
                                else {
                                    continue;
                                };
                                let session = sessions.iter().find(|v| v["agent_id"] == agent.id);
                                if session.is_some_and(|s| {
                                    matches!(
                                        s["status"].as_str(),
                                        Some("stopped" | "exited" | "lost")
                                    )
                                }) {
                                    continue;
                                }
                                keep.insert(run.pane.clone());
                                if self.needs_frame(&agent.id, &run.id) {
                                    due.insert(run.pane.clone());
                                }
                                if panes.get(&run.pane).is_none_or(|p| p.run != run.id) {
                                    let session =
                                        sessions.iter().find(|v| v["agent_id"] == agent.id);
                                    panes.insert(
                                        run.pane.clone(),
                                        UpdatePane {
                                            agent: agent.id.clone(),
                                            run: run.id.clone(),
                                            harness: session
                                                .and_then(|s| s["harness"].as_str())
                                                .unwrap_or(crate::session::harness(&agent.argv))
                                                .into(),
                                            status: session
                                                .and_then(|s| s["status"].as_str())
                                                .unwrap_or_default()
                                                .into(),
                                            text: String::new(),
                                            next: now,
                                            gap: Duration::from_millis(250),
                                            dialog: None,
                                        },
                                    );
                                }
                            }
                            panes.retain(|pane, _| keep.contains(pane));
                            registry = current;
                            discovery = now;
                            discover_gap = Duration::from_secs(2);
                        }
                        let tracked: Vec<_> = panes
                            .iter()
                            .map(|(pane, p)| (pane.clone(), p.harness.clone(), p.status.clone()))
                            .collect();
                        control.watch(&panes.keys().cloned().collect::<Vec<_>>());
                        covered = control.track(&tracked, &[]);
                        control.sweep();
                    }
                    changed |= new_registry;
                }
                let docs_stamp = stamp(&core.state.join("docs.json"));
                let docs_changed = files[0] != docs_stamp;
                if registry_changed || input_changed || docs_changed || legacy_notice {
                    self.publish("legacy-catalog", &[], None);
                }
                let presence: Vec<_> = project_roots.iter().map(|p| p.try_exists().ok()).collect();
                let roots_changed = project_presence != presence;
                project_presence = presence;
                let projects_version = self.catalog_version();
                if (registry_changed
                    || docs_changed
                    || roots_changed
                    || projects_view.is_none()
                    || catalog_reads.contains("projects"))
                    && let Ok(projects) = mobile::api(core, "/api/projects", &json!({}))
                {
                    let changed = catalog_changed(&mut projects_view, projects);
                    if changed && roots_changed {
                        self.publish("legacy-catalog", &[], None);
                    }
                    if let Some(view) = projects_view
                        .as_ref()
                        .filter(|_| changed || catalog_reads.contains("projects"))
                    {
                        self.publish_catalog("projects", view, &projects_version);
                    }
                }
                if docs_changed || documents_view.is_none() || catalog_reads.contains("documents") {
                    files[0] = docs_stamp;
                    changed = true;
                    let documents_version = self.catalog_version();
                    let changed =
                        catalog_changed(&mut documents_view, mobile::documents(core, true));
                    if let Some(view) = documents_view
                        .as_ref()
                        .filter(|_| changed || catalog_reads.contains("documents"))
                    {
                        self.publish_catalog("documents", view, &documents_version);
                    }
                }
                let threads = stamp(&mdv::threads::store_path());
                if files[1] != threads {
                    files[1] = threads;
                    changed = true;
                    self.publish("threads", &[], None);
                }
                changed |= input_changed || catalog_notice;
                if now >= discovery {
                    let next = transcript_paths(&profiles, &paths);
                    if next != paths {
                        paths = next;
                        transcripts = paths.iter().map(|p| stamp(p)).collect();
                        let ids: Vec<_> = profiles.iter().map(|a| a.id.clone()).collect();
                        self.publish("conversation", &ids, None);
                    }
                    path_agents = paths
                        .iter()
                        .map(|path| transcript_agents(&profiles, path))
                        .collect();
                    discovery = now + discover_gap;
                    discover_gap = (discover_gap * 2).min(Duration::from_secs(60));
                }
                for ((path, before), agents) in paths.iter().zip(&mut transcripts).zip(&path_agents)
                {
                    let current = stamp(path);
                    if current != *before {
                        *before = current;
                        changed = true;
                        self.publish("conversation", agents, None);
                    }
                }
                metadata_gap = if changed {
                    Duration::from_millis(250)
                } else {
                    (metadata_gap * 2).min(Duration::from_secs(2))
                };
                metadata = now + metadata_gap;
                catalog_notice = false;
                legacy_notice = false;
                catalog_reads.clear();
            }
            let ready: Vec<_> = due
                .iter()
                .filter(|pane| panes.get(*pane).is_none_or(|p| now >= p.next))
                .cloned()
                .collect();
            for pane in ready {
                due.remove(&pane);
                let Some(p) = panes.get_mut(&pane) else {
                    continue;
                };
                let interested = self.interested(&p.agent, &p.run);
                let read = if interested {
                    control.read_joined(&pane, &p.run)
                } else {
                    control
                        .read_screens(&[(&pane, &p.run, 0)])
                        .and_then(|mut reads| reads.pop())
                };
                let Some(Ok(Some(screen))) = read else {
                    p.next = now + Duration::from_millis(250);
                    self.publish("state", std::slice::from_ref(&p.agent), None);
                    continue;
                };
                let status = crate::session::screen_status(&p.harness, &screen.text, "");
                let status_changed = p.status != status;
                let dialog = (status == "blocked").then(|| {
                    serde_json::to_string(&crate::session::screen_dialog(&screen.text))
                        .unwrap_or_default()
                });
                let dialog_changed = p.dialog != dialog;
                p.dialog = dialog;
                if status_changed || dialog_changed {
                    p.status = status.into();
                    self.publish("state", std::slice::from_ref(&p.agent), None);
                    catalog_notice |= status_changed && modern_pages;
                }
                let lines = crate::composing::label_suggestion(&p.harness, &screen.text);
                let lines: Vec<_> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
                let text = lines[lines.len().saturating_sub(60)..]
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                if interested && (text != p.text || self.needs_frame(&p.agent, &p.run)) {
                    self.publish(
                        "frame",
                        &[],
                        Some(Arc::new(UpdateFrame {
                            agent: p.agent.clone(),
                            run: p.run.clone(),
                            wire: format!(
                                "event: frame\ndata: {}\n\n",
                                json!({"agent_id":p.agent,"run":p.run,"pane":pane,"text":text})
                            ),
                        })),
                    );
                }
                p.text = text;
                p.gap = if interested || status_changed {
                    Duration::from_millis(250)
                } else {
                    (p.gap * 2).min(Duration::from_secs(1))
                };
                p.next = Instant::now() + p.gap;
                // A transcript normally advances alongside output. Look only at this pane's
                // files here; unrelated transcripts keep the adaptive metadata cadence.
                for ((path, before), agents) in paths.iter().zip(&mut transcripts).zip(&path_agents)
                {
                    if agents.contains(&p.agent) {
                        let current = stamp(path);
                        if current != *before {
                            *before = current;
                            self.publish("conversation", agents, None);
                        }
                    }
                }
            }
            let next = due
                .iter()
                .filter_map(|p| panes.get(p).map(|p| p.next))
                .chain([if catalog_notice {
                    Instant::now()
                } else {
                    metadata
                }])
                .min()
                .unwrap_or(metadata);
            first = match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Ok(wake) => Some(wake),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
        }
        control.close();
    }
}
fn transcript_agents(agents: &[crate::Agent], path: &Path) -> Vec<String> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    agents
        .iter()
        .filter(|a| {
            a.conversation
                .as_deref()
                .is_some_and(|id| name.contains(id))
                || crate::session::harness(&a.argv) == "opencode" && name.starts_with("opencode.db")
                || crate::session::harness(&a.argv) == "hermes" && {
                    let db = crate::conversation::hermes_db(&a.argv);
                    path == db || path == db.with_extension("db-wal")
                }
        })
        .map(|a| a.id.clone())
        .collect()
}

fn transcript_paths(
    agents: &[crate::Agent],
    known: &[std::path::PathBuf],
) -> Vec<std::path::PathBuf> {
    let mut paths = vec![];
    for a in agents {
        let Some(id) = a
            .conversation
            .as_deref()
            .filter(|id| crate::find::transcripts::valid_id(id))
        else {
            continue;
        };
        match crate::session::harness(&a.argv) {
            "claude" => {
                if let Ok(cwd) = crate::session::effective_cwd(&a.argv, &a.cwd) {
                    paths.push(
                        crate::session::claude_home(&a.argv)
                            .join("projects")
                            .join(crate::find::transcripts::slug(&cwd))
                            .join(format!("{id}.jsonl")),
                    );
                }
            }
            "codex" => {
                if crate::session::is_agent_on(&a.argv) {
                    if let Ok(Some(path)) = crate::session::launcher_rollout_path(&a.argv, id) {
                        paths.push(path);
                    }
                } else if let Ok(Some(home)) = crate::session::codex_home(&a.argv, Some(id)) {
                    let suffix = format!("-{id}.jsonl");
                    if let Some(path) = known.iter().find(|p| {
                        p.starts_with(home.join("sessions"))
                            && p.file_name()
                                .is_some_and(|n| n.to_string_lossy().ends_with(&suffix))
                            && p.is_file()
                    }) {
                        paths.push(path.clone());
                        continue;
                    }
                    let mut dirs = vec![(home.join("sessions"), 0)];
                    while let Some((dir, depth)) = dirs.pop() {
                        for file in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                            let Ok(kind) = file.file_type() else { continue };
                            if kind.is_dir() && depth < 4 {
                                dirs.push((file.path(), depth + 1));
                            } else if kind.is_file()
                                && file.file_name().to_string_lossy().ends_with(&suffix)
                            {
                                paths.push(file.path());
                            }
                        }
                    }
                }
            }
            "hermes" => {
                let db = crate::conversation::hermes_db(&a.argv);
                paths.push(db.with_extension("db-wal"));
                paths.push(db);
            }
            "opencode" => {
                let home = std::env::var_os("XDG_DATA_HOME")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| {
                        std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                            .join(".local/share")
                    });
                paths.push(home.join("opencode/opencode.db"));
                paths.push(home.join("opencode/opencode.db-wal"));
            }
            _ => {}
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

/// Loopback or Tailscale's RFC 6598 IPv4 and fd7a:115c:a1e0::/48 IPv6 ranges.
pub fn listen_allowed(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_loopback() || (v.octets()[0] == 100 && v.octets()[1] & 0xc0 == 64),
        IpAddr::V6(v) => v.is_loopback() || v.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// A regular file with no group or other access, holding at least 32 visible ASCII characters.
pub fn read_token(path: &Path) -> Result<String> {
    use std::os::unix::fs::PermissionsExt;
    let m = std::fs::symlink_metadata(path).context("token file")?;
    ensure!(m.is_file(), "token file must be a regular file");
    ensure!(
        m.permissions().mode() & 0o077 == 0,
        "token file must be mode 0600 (no group or other access)"
    );
    let t = std::fs::read_to_string(path).context("token file")?;
    let t = t.trim();
    ensure!(
        t.len() >= 32 && t.bytes().all(|b| b.is_ascii_graphic()),
        "token must be at least 32 visible ASCII characters"
    );
    Ok(t.to_string())
}

/// Compare without stopping at the first difference.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

fn secret() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}
fn hash(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}
fn timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
#[derive(Default)]
struct Sessions {
    active: HashMap<String, Instant>,
    codes: login_codes::Codes,
    /// Who each Tailscale peer is (its device name when it is the person's own), for a while.
    owners: HashMap<IpAddr, (Instant, Option<tailnet::Node>)>,
}
impl Sessions {
    fn remember(&mut self, hash: &str, now: Instant) {
        self.active
            .retain(|_, used| now.saturating_duration_since(*used) < IDLE_TIMEOUT);
        if self.active.len() >= MAX_SESSIONS
            && !self.active.contains_key(hash)
            && let Some(oldest) = self
                .active
                .iter()
                .min_by_key(|(_, t)| *t)
                .map(|(k, _)| k.clone())
        {
            self.active.remove(&oldest);
        }
        self.active.insert(hash.to_owned(), now);
    }
}
/// A device cookie is 64 hex characters; the store keeps only its hash.
fn device_cookie_id(req: &Request) -> Option<&str> {
    header(req, "cookie")
        .and_then(|v| {
            v.split(';')
                .find_map(|c| c.trim().strip_prefix("pctl-device="))
        })
        .filter(|c| c.len() == 64 && c.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// How long a Tailscale peer's identity is trusted before `tailscale whois` is asked again.
const PEER_TTL: Duration = Duration::from_secs(60);

/// First-visit cookie for a verified Tailscale peer. Host and Origin still bind the request.
fn tailnet_cookie(
    core: &Core,
    listener: &Listener,
    sessions: &Mutex<Sessions>,
    req: &Request,
    peer: Option<IpAddr>,
) -> Option<String> {
    let node = request_node(listener, sessions, req, peer)?;
    let store = devices::Store::new(&core.state);
    let now = timestamp();
    if let Some(id) = device_cookie_id(req) {
        match store.authorize(&hash(id), now).ok().flatten() {
            // A browser paired with the token counts as its node's token login (no new step for
            // it); one that entered through a node never makes another node known.
            Some(d) if d.node.is_none() => {
                let _ = remember_node(&store, listener, sessions, peer, now);
                return None;
            }
            Some(_) => return None,
            None => {}
        }
    }
    remember_node(&store, listener, sessions, peer, now).ok()?;
    let id = node_cookie_id(listener, &node).ok()?;
    sessions.lock().ok()?.remember(&hash(&id), Instant::now());
    Some(device_cookie(&id, devices::AGE))
}

fn node_cookie_id(listener: &Listener, node: &tailnet::Node) -> Result<String> {
    // Stable across page loads and listener restarts without storing a bearer secret in metadata.
    Ok(hash(&format!(
        "tailnet-cookie:{}\0{}",
        node.stable,
        read_token(listener.token_file)?
    )))
}

fn request_node(
    listener: &Listener,
    sessions: &Mutex<Sessions>,
    req: &Request,
    peer: Option<IpAddr>,
) -> Option<tailnet::Node> {
    if req.headers.iter().filter(|(key, _)| key == "host").count() != 1
        || header(req, "host") != listener.origin.strip_prefix("http://")
        || !origin_ok(req, &listener.origin)
    {
        return None;
    }
    peer_node(listener, sessions, peer)
}

/// The Tailscale node a request comes from (`tailscale whois`, kept a minute).
fn peer_node(
    listener: &Listener,
    sessions: &Mutex<Sessions>,
    peer: Option<IpAddr>,
) -> Option<tailnet::Node> {
    let peer = peer.filter(|p| listener.tailnet_owner && tailnet::checkable(*p))?;
    let cached = sessions
        .lock()
        .ok()?
        .owners
        .get(&peer)
        .filter(|(at, _)| at.elapsed() < PEER_TTL)
        .map(|(_, node)| node.clone());
    match cached {
        Some(node) => node,
        None => {
            let node = tailnet::peer(peer);
            sessions
                .lock()
                .ok()?
                .owners
                .insert(peer, (Instant::now(), node.clone()));
            node
        }
    }
}

/// Retain a resolved node so its browser cookies share the existing revocation bookkeeping.
fn remember_node(
    store: &devices::Store,
    listener: &Listener,
    sessions: &Mutex<Sessions>,
    peer: Option<IpAddr>,
    now: u64,
) -> Result<()> {
    let Some(node) = peer_node(listener, sessions, peer) else {
        return Ok(());
    };
    let key = hash(&node_cookie_id(listener, &node)?);
    let label = format!("tailnet node: {}", node.name);
    store.register_node(&node.stable, &key, &label, now)?;
    Ok(())
}

fn device_cookie(value: &str, age: u64) -> String {
    format!("pctl-device={value}; Path=/; HttpOnly; SameSite=Strict; Max-Age={age}")
}
pub fn manage_devices(core: &Core, revoke: Option<&str>, all: bool) -> Result<Value> {
    crate::action::Actor::from_env(core).require_session(core)?;
    let store = devices::Store::new(&core.state);
    if all || revoke.is_some() {
        Ok(json!({"revoked": store.revoke(revoke, timestamp())?}))
    } else {
        store.list(timestamp())
    }
}

// A timeout on each read alone can be extended forever by a trickling client.
struct DeadlineReader<'a> {
    stream: &'a TcpStream,
    deadline: Instant,
}

impl Read for DeadlineReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self
            .deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::TimedOut, "request deadline"))?;
        self.stream
            .set_read_timeout(Some(left.min(REQUEST_TIMEOUT)))?;
        self.stream.read(buf)
    }
}

fn log_target(method: &str, path: &str) -> String {
    format!("{} {}", method, path.split('?').next().unwrap_or(""))
        .chars()
        .take(256)
        .flat_map(char::escape_default)
        .take(1024)
        .collect()
}

#[derive(Clone)]
struct Request {
    method: String,
    path: String,
    auth: Option<String>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn read_head(r: &mut impl BufRead) -> Result<(Request, usize)> {
    let mut head = String::new();
    let mut used = 0;
    loop {
        let mut line = String::new();
        let n = r.by_ref().take(MAX_HEAD - used).read_line(&mut line)?;
        used += n as u64;
        ensure!(
            n > 0 && line.ends_with('\n'),
            "head too large or connection closed"
        );
        if line.trim_end().is_empty() {
            break;
        }
        head.push_str(&line);
    }
    let mut lines = head.lines();
    let mut first = lines.next().unwrap_or("").split(' ');
    let (method, path) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
    let (mut len, mut auth) = (0, None);
    let mut headers = Vec::new();
    let mut has_length = false;
    for l in lines {
        let (k, v) = l.split_once(':').context("invalid header")?;
        headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        match k.trim().to_ascii_lowercase().as_str() {
            "content-length" => {
                ensure!(!has_length, "duplicate content-length");
                has_length = true;
                len = v.trim().parse().context("content-length")?;
            }
            "transfer-encoding" => bail!("transfer encoding unsupported"),
            "authorization" => auth = v.trim().strip_prefix("Bearer ").map(str::to_string),
            _ => {}
        }
    }
    let limit = if method == "POST" && path == "/api/upload" {
        MAX_UPLOAD_BODY
    } else {
        MAX_BODY
    };
    ensure!(len <= limit, "body too large");
    Ok((
        Request {
            method: method.into(),
            path: path.into(),
            auth,
            headers,
            body: Vec::new(),
        },
        len,
    ))
}

#[cfg(test)]
fn read_request(r: &mut impl BufRead) -> Result<Request> {
    let (mut req, len) = read_head(r)?;
    req.body.resize(len, 0);
    r.read_exact(&mut req.body)?;
    Ok(req)
}

fn respond(
    s: &mut TcpStream,
    code: u16,
    ctype: &str,
    body: &[u8],
    cookie: Option<&str>,
) -> std::io::Result<()> {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        409 => "Conflict",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let cookie = cookie
        .map(|c| format!("Set-Cookie: {c}\r\n"))
        .unwrap_or_default();
    write!(
        s,
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\n{cookie}Content-Length: {}\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n\
         X-Frame-Options: DENY\r\nContent-Security-Policy: {CSP}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    s.write_all(body)
}

/// Whether the client sends something within `FIRST_BYTE` (not closing, not staying silent).
fn first_byte(s: &TcpStream) -> bool {
    let _ = s.set_read_timeout(Some(FIRST_BYTE));
    matches!(s.peek(&mut [0u8; 1]), Ok(n) if n > 0)
}
// Send FIN before draining: closing with unread input can reset away the HTTP response.
fn reject(s: &mut TcpStream, code: u16, body: &[u8], deadline: Instant) {
    let _ = respond(s, code, "text/plain", body, None);
    drain_rejected(s, deadline);
}
fn drain_rejected(s: &mut TcpStream, deadline: Instant) {
    let _ = s.shutdown(std::net::Shutdown::Write);
    let drain = DeadlineReader {
        stream: &*s,
        deadline: deadline.min(Instant::now() + Duration::from_millis(50)),
    };
    let _ = std::io::copy(&mut drain.take(1 << 20), &mut std::io::sink());
}

/// Every route of the phone's API; a route that is not here is not served.
const ROUTES: &[&str] = &[
    #[cfg(test)]
    "/api/test-delegated-shell",
    "/api/sessions",
    "/api/screen",
    "/api/conversation",
    "/api/keys",
    "/api/prompt",
    "/api/prompt-status",
    "/api/prompt-key",
    "/api/upload",
    "/api/session-start",
    "/api/session-stop",
    "/api/session-restart",
    "/api/session-end",
    "/api/session-remove",
    "/api/project-main",
    "/api/project-remove",
    "/api/session-shell",
    "/api/memory",
    "/api/projects",
    "/api/documents",
    "/api/document-machines",
    "/api/document-read",
    "/api/document-done",
    "/api/themes",
    "/api/shortcuts",
];

/// The JSON API. Every call is a POST with a JSON body; names travel in the body, not the URL.
fn api(
    core: &Core,
    path: &str,
    body: &[u8],
    allow_shell: bool,
    token: Option<&str>,
    device: &str,
    reads: Option<mobile::ReadAccess<'_>>,
) -> (u16, Value) {
    api_with_caller(
        core,
        path,
        body,
        allow_shell,
        token,
        device,
        ApiCaller {
            actor: &Actor::Person {
                device: format!("phone:{device}"),
            },
            reads,
        },
    )
}

pub(crate) fn api_as(
    core: &Core,
    path: &str,
    body: &[u8],
    allow_shell: bool,
    token: Option<&str>,
    device: &str,
    actor: &Actor,
) -> (u16, Value) {
    api_with_caller(
        core,
        path,
        body,
        allow_shell,
        token,
        device,
        ApiCaller { actor, reads: None },
    )
}
struct ApiCaller<'a> {
    actor: &'a Actor,
    reads: Option<mobile::ReadAccess<'a>>,
}
fn api_with_caller(
    core: &Core,
    path: &str,
    body: &[u8],
    allow_shell: bool,
    token: Option<&str>,
    device: &str,
    caller: ApiCaller<'_>,
) -> (u16, Value) {
    let actor = caller.actor;
    let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
    if mobile::SESSION_ROUTES.contains(&path)
        && v.get("machine")
            .is_some_and(|m| !m.is_null() && m.as_str() != Some(""))
    {
        let (status, mut reply) = mobile::session_remote(path, &v, allow_shell, device, caller.reads)
            .unwrap_or_else(|e| {
                let message = format!("{e:#}");
                if crate::error_code(&message) == "outcome_unknown" {
                    return (409, json!({"result":"outcome_unknown", "error_code":"outcome_unknown",
                        "error":"The session may have received your request. Do not resend; check the session."}));
                }
                (
                    400,
                    json!({"error":message,"error_code":crate::error_code(&message)}),
                )
            });
        if status >= 400
            && let (Some(token), Some(error)) = (token, reply["error"].as_str())
        {
            reply["error"] = json!(crate::redact_credential(error, token));
        }
        return (status, reply);
    }
    let name = v["name"].as_str().unwrap_or("");
    let core = core.for_web(allow_shell);
    let core = &core;
    if !ROUTES.contains(&path) {
        return (404, json!({"error": "not found"}));
    }
    let _expected = match crate::session::Expecting::enter(core, name, v.get("expected")) {
        Ok(guard) => guard,
        Err(e) => return (400, json!({"error":format!("{e:#}")})),
    };
    let r = match path {
        "/api/upload" => mobile::upload(core, &v),
        #[cfg(test)]
        "/api/test-delegated-shell" => tests::delegated_shell(core, &v),
        "/api/sessions" => core.session_list().map(|all| session_catalog(&all)),
        "/api/screen" => {
            let lines = v["lines"].as_u64().unwrap_or(60).clamp(1, 500) as usize;
            let read = || core.session_get(name).and_then(|mut s| {
                let registry = core.registry()?;
                if let Ok(a) = core.by_name(&registry, name) && core.live_harness(a) == "hermes" {
                    s["harness"] = json!("hermes");
                }
                // A stopped session has no screen; its status is what the page shows its card by.
                let text = if s["status"] == "stopped" { String::new() } else { core.session_read(name, lines)? };
                // The dialog a person can answer here, read from the visible screen.
                // The input count first: an input after it makes the tap stale, never the other way round.
                let (dialog, seen, input_notice, dialog_cut_off) = if s["status"] == "blocked" || (s["harness"] == "hermes" && s["status"] == "unknown") {
                    let inputs = core.input_epoch(s["agent_id"].as_str().unwrap_or_default(), s["run_id"].as_str().unwrap_or_default())?;
                    let appearance = core.answer_appearance_revision(s["run_id"].as_str().unwrap_or_default())?;
                    let (raw, columns) = core.session_answer_frame(name)?;
                    if s["harness"] == "hermes" && crate::session::hermes_secret_prompt(&raw) {
                        (None, None, Some(if s["status"] == "unknown" {
                            "Waiting for Hermes input to become ready. Answer any open form at the computer."
                        } else {
                            "Answer this at the computer."
                        }), false)
                    } else if s["status"] != "blocked" {
                        (None, None, None, false)
                    } else {
                        let parsed = crate::session::screen_dialog(&raw);
                        let dialog_cut_off = parsed.as_ref().map_or_else(|| raw.contains("Permission required") || raw.contains("Would you like to run the following command?") || raw.contains("Press enter to confirm or esc to cancel") || crate::session::partial_claude_permission(&raw), |d| !crate::session::dialog_is_whole(&raw, d, columns));
                        let identity = crate::session::answer_identity(&raw, parsed.as_ref(), !dialog_cut_off && parsed.is_some())?;
                        let inputs = inputs.checked_add(core.observe_answer(&s, Some((&identity, appearance)))?).context("answer revision exhausted")?;
                        let dialog = parsed.map(|mut d| { if dialog_cut_off { d.choices.clear(); } crate::session::Dialog { inputs, ..d } });
                        let seen = Some(json!({"run": s["run_id"], "inputs": inputs, "text": raw, "screen": true}));
                        (dialog, seen, None, dialog_cut_off)
                    }
                } else { (None, None, None, false) };
                let input_notice = if s["hermes_chip"]==true {
                    Some("Unsubmitted paste in Hermes. Clear or send it at the computer to release held messages.")
                } else { input_notice };
                Ok(json!({"name": name, "agent_id":s["agent_id"], "harness":s["harness"], "conversation":s["conversation"], "status": s["status"], "run": s["run_id"], "prompt_epoch":crate::now(), "text": text, "dialog": dialog, "seen": seen, "input_notice":input_notice, "dialog_cut_off":dialog_cut_off, "delivery_error":s["tell_delivery_error"], "queued":s["tell_queue"], "held_since":s["held_since"], "stalled":s["tell_stalled"], "hold":s["tell_hold"]}))
            });
            let mut result = read();
            // A competing observation can finish this capture's appearance. Recapture the
            // screen, never the person's input; unchanged/idle reads still take one sample.
            for _ in 0..2 {
                if !result.as_ref().err().is_some_and(|e| e.is::<crate::session::AnswerCaptureChanged>()) { break; }
                result = read();
            }
            result
        }
        // The session's conversation from its harness's transcript, read by the same rule as its
        // screen: the newest turns, the last one again from the part the page may not have whole
        // plus any new (`since`, `part`), older ones (`before`, and `part` for the earlier parts of
        // that turn), or one tool's whole result (`tool`). No transcript: the page shows the pane.
        "/api/conversation" => core.session_get(name).and_then(|s| {
            let harness = s["harness"].as_str().unwrap_or("");
            let registry = core.registry()?;
            let profile = core.by_name(&registry, name)?;
            let Some(mut page) = crate::conversation::page(harness, s["conversation"].as_str(), s["cwd"].as_str().unwrap_or(""), &profile.argv, &v, core, &profile.id)? else {
                return Ok(json!({"source": "pane", "agent_id":s["agent_id"], "conversation":s["conversation"], "status": s["status"]}));
            };
            if !v["tool"].is_object() {
                page["source"] = json!("transcript");
                for key in ["agent_id", "conversation", "harness", "status"] {
                    page[key] = s[key].clone();
                }
            }
            Ok(page)
        }),
        "/api/keys" => (|| {
            let key = v["key"].as_str().unwrap_or("");
            let seen: Option<crate::session::Shown> = (!v["seen"].is_null())
                .then(|| serde_json::from_value(v["seen"].clone()))
                .transpose()
                .context("seen: the run, its input count and the dialog text the page showed")?;
            // A digit only answers the dialog the page showed; the session checks it is still there.
            let needs_seen = matches!(key, "Space" | "BTab") || (key.len() == 1 && key.as_bytes()[0].is_ascii_digit());
            ensure!(crate::session::web_dialog_key(key) && (!needs_seen || seen.is_some()), "unsupported web key");
            do_action(
                core,
                actor,
                Action::Keys {
                    target: name.to_owned(),
                    run: None,
                    keys: vec![(false, key.to_owned())],
                    via: None,
                    shell: allow_shell,
                    seen,
                },
            )
            .into_result()
        })(),
        "/api/prompt-key" => prompt_receipts::key(&v),
        "/api/prompt-status" => prompt_receipts::status(core, name, &v),
        "/api/prompt" => core.session_get(name).and_then(|s| {
            let expected = v.get("run").filter(|v| !v.is_null()).map(|v|
                v.as_str().filter(|v| !v.is_empty()).context("run must be a nonempty string")).transpose()?;
            let harness = s["foreground"]["harness"].as_str().or(s["harness"].as_str()).unwrap_or("");
            ensure!(allow_shell || !matches!(harness, "" | "none" | "bash"),
                "shell input refused (requires --allow-shell)");
            prompt_receipts::send(core, name, &v, ||
                crate::bridge::with_uploads(core, name, &v, |attachment_run|
                    core.session_prompt_person_for_run(name, expected.or(attachment_run), v["text"].as_str().unwrap_or(""))))
        }),
        "/api/project-remove" => (|| {
            let project = v["project"].as_str().context("project required")?;
            let outcome = do_action(core, actor, Action::ProjectRemove { project:project.into(), sessions:Some(vec![]) });
            let say = outcome.say.clone();
            outcome.into_result().map(|_|json!({"say":say}))
        })(),
        "/api/session-start" | "/api/session-stop" | "/api/session-restart" | "/api/session-end"
        | "/api/session-remove" | "/api/project-main" => {
            let target = name.to_string();
            let run = v["run"].as_str().map(String::from);
            let action = match path {
                "/api/session-start" => Action::SessionStart { target, new: v["new"] == true, immediate: false },
                "/api/session-stop" => Action::SessionStop { target, run },
                "/api/session-restart" => Action::SessionRestart { target, force: false, new: false, run: None, immediate: false },
                // The run the person saw; one that started since is not stopped.
                "/api/session-end" => Action::SessionEnd { name: target, note: v["note"].as_str().map(String::from), outcome: v["outcome"].as_str().map(String::from), run: Some(run.unwrap_or_default()) },
                "/api/session-remove" => Action::SessionRemove { name: target },
                _ => match core.registry().and_then(|r| Ok(core.by_name(&r, name)?.project_id.clone())) {
                    Ok(project) => Action::SetMain { project, session: target },
                    Err(e) => return (400, json!({"error": format!("{e:#}"), "error_code": crate::error_code(&format!("{e:#}"))})),
                },
            };
            let outcome = do_action(core, actor, action);
            let say = outcome.say.clone();
            outcome.into_result().map(|value| {
                let session=if value["agent_id"].is_string(){Some(value)}else if path=="/api/session-stop"{core.session_get(name).ok()}else{None};
                json!({"say":say,"session":session})
            })
        }
        // The card's Exit to shell: a shell in the session's folder, which the phone then opens.
        "/api/session-shell" => (|| {
            let s = core.session_get(name)?;
            let project = s["project"].as_str().context("the session has no project")?;
            let taken: Vec<String> = core.registry()?.agents.into_iter().map(|a| a.name).collect();
            let shell = crate::app::terminal_name(project, &|c| taken.iter().any(|t| t == c));
            core.session_add(&shell, std::path::Path::new(s["cwd"].as_str().unwrap_or_default()), Some(project),
                vec![crate::bridge::bash(), "-l".into()], None, None, None, None, None)?;
            Ok(json!({"name": shell, "say": format!("Opened {shell} in {name}'s folder")}))
        })(),
        "/api/memory" | "/api/projects" | "/api/documents" | "/api/document-machines" | "/api/document-read" | "/api/document-done" | "/api/themes"
        | "/api/shortcuts" => mobile::api(core, path, &v),
        _ => return (404, json!({"error": "not found"})),
    };
    match r {
        Ok(v) if v["result"] == "outcome_unknown" => (
            409,
            json!({
                "result":"outcome_unknown", "error_code":"outcome_unknown",
                "error":"Submission outcome unknown; check the recipient before resending. The original is saved and never replayed automatically."
            }),
        ),
        Ok(v) => (200, v),
        Err(e) => {
            let m = format!("{e:#}");
            let m = token.map_or(m.clone(), |token| crate::redact_credential(&m, token));
            let code = if m.starts_with("blocked") || crate::error_code(&m) == "outcome_unknown" {
                409
            } else {
                400
            };
            (
                code,
                json!({"error": m, "error_code": crate::error_code(&m)}),
            )
        }
    }
}

struct Landings {
    documents: String,
    documents_configured: bool,
    terminal: Option<String>,
}
struct Listener<'a> {
    conversations: mobile::ConversationRemotes,
    token_file: &'a Path,
    /// The listener accepts verified Tailscale peers without browser pairing.
    tailnet_owner: bool,
    landings: &'a Landings,
    origin: String,
    documents: bool,
    allow_shell: bool,
}

fn header<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}
fn origin_ok(req: &Request, origin: &str) -> bool {
    let origins: Vec<_> = req.headers.iter().filter(|(k, _)| k == "origin").collect();
    origins.is_empty()
        || (origins.len() == 1
            && origins[0].1.strip_suffix(":80").unwrap_or(&origins[0].1) == origin)
}
fn write_refusal(req: &Request, listener: &Listener) -> Option<mdweb::Reply> {
    let route = req.path.split('?').next().unwrap_or("");
    if (req.method == "POST" || route == "/api/stream") && !origin_ok(req, &listener.origin) {
        Some(json_reply(
            403,
            json!({
                "error":"This address is not allowed. Open PCTL at its numeric address.",
                "error_code":"origin_refused",
                "open_url":format!("{}/",listener.origin),
            }),
        ))
    } else if req.method == "POST"
        && (route.starts_with("/api/") || !listener.documents)
        && (header(req, "content-type")
            .is_none_or(|v| v.split(';').next() != Some("application/json"))
            || ((req.auth.is_none() || route == "/api/qr") && header(req, "x-pctl") != Some("1")))
    {
        Some(docs::text(
            403,
            "JSON and X-PCTL headers required for browser writes",
        ))
    } else {
        None
    }
}
fn request_device(
    core: &Core,
    req: &Request,
    listener: &Listener,
    sessions: &Mutex<Sessions>,
    peer: Option<IpAddr>,
) -> Result<Option<devices::Device>> {
    let store = devices::Store::new(&core.state);
    let now = timestamp();
    let device = device_cookie_id(req)
        .map(hash)
        .map(|h| store.authorize(&h, now))
        .transpose()?
        .flatten();
    let device = device.filter(|d| {
        d.node
            .as_deref()
            .is_none_or(|node| store.authorize_node(node, now).ok().flatten().is_some())
    });
    if device.is_some() {
        return Ok(device);
    }
    let Some(node) = request_node(listener, sessions, req, peer) else {
        return Ok(None);
    };
    remember_node(&store, listener, sessions, peer, now)?;
    store.authorize_node(&node.stable, now)
}
fn json_reply(status: u16, value: Value) -> mdweb::Reply {
    let mut reply = docs::text(status, &value.to_string());
    reply.headers[0].1 = "application/json".into();
    reply
}
fn unauthorized(message: &str) -> mdweb::Reply {
    std::thread::sleep(Duration::from_secs(1));
    json_reply(401, json!({"error":message}))
}
fn write_reply(
    s: &mut TcpStream,
    reply: &mdweb::Reply,
    cookie: Option<&str>,
) -> std::io::Result<()> {
    write!(
        s,
        "HTTP/1.1 {} Reply\r\nContent-Length: {}\r\nConnection: close\r\n",
        reply.status,
        reply.body.len()
    )?;
    s.write_all(b"X-Frame-Options: DENY\r\n")?;
    for (key, value) in &reply.headers {
        write!(s, "{key}: {value}\r\n")?;
    }
    if let Some(cookie) = cookie {
        write!(s, "Set-Cookie: {cookie}\r\n")?;
    }
    s.write_all(b"\r\n")?;
    s.write_all(&reply.body)
}
fn handle(
    core: &Core,
    listener: &Listener,
    sessions: &Mutex<Sessions>,
    pages: &Arc<wide::Pages>,
    updates: &Arc<Updates>,
    s: &mut TcpStream,
    deadline: Instant,
) -> (u16, String) {
    // A one-byte head buffer cannot prefetch an unauthorized upload body.
    let mut reader = BufReader::with_capacity(
        1,
        DeadlineReader {
            stream: &*s,
            deadline,
        },
    );
    let (mut req, len) = match read_head(&mut reader) {
        Ok(req) => req,
        Err(_) => {
            reject(s, 400, b"bad request", deadline);
            return (400, "-".into());
        }
    };
    let peer = s.peer_addr().ok().map(|a| a.ip());
    if req.method == "POST" && req.path == "/api/upload" {
        let refused = if listener.documents {
            Some(docs::text(405, "The document service is GET only"))
        } else if let Some(reply) = write_refusal(&req, listener) {
            Some(reply)
        } else {
            let bearer = req.auth.as_ref().is_some_and(|a| {
                read_token(listener.token_file)
                    .is_ok_and(|token| same(a.as_bytes(), token.as_bytes()))
            });
            match request_device(core, &req, listener, sessions, peer) {
                Ok(device) if bearer || device.is_some() => None,
                Ok(_) => Some(unauthorized("unauthorized")),
                Err(_) => Some(json_reply(
                    503,
                    json!({"error":"login or device service unavailable"}),
                )),
            }
        };
        if let Some(reply) = refused {
            drop(reader);
            let _ = write_reply(s, &reply, None);
            drain_rejected(s, deadline);
            return (reply.status, "POST /api/upload".into());
        }
        reader.get_mut().deadline = Instant::now() + UPLOAD_TIMEOUT;
    }
    req.body.resize(len, 0);
    if reader.read_exact(&mut req.body).is_err() {
        drop(reader);
        reject(s, 400, b"bad request", deadline);
        return (400, "-".into());
    }
    drop(reader);
    let tokens: Vec<_> = std::iter::once(listener.token_file)
        .filter_map(|p| read_token(p).ok())
        .collect();
    let mut method = req.method.clone();
    let mut path = req.path.clone();
    for credential in tokens.iter().map(String::as_str).chain(req.auth.as_deref()) {
        method = crate::redact_credential(&method, credential);
        path = crate::redact_credential(&path, credential);
    }
    let what = log_target(&method, &path);
    let route = req.path.split('?').next().unwrap_or("");
    let shell_page = mobile::page_route(route);
    let app_asset: Option<(&str, &[u8])> = match route {
        "/icon-180.png" => Some(("image/png", include_bytes!("web/icon-180.png"))),
        "/icon-192.png" => Some(("image/png", include_bytes!("web/icon-192.png"))),
        "/icon-512.png" => Some(("image/png", include_bytes!("web/icon-512.png"))),
        _ => None,
    };
    let public = req.method == "GET"
        && (matches!(route, "/login.js" | "/theme-init.js" | "/app.css")
            || (!listener.documents
                && (shell_page
                    || matches!(
                        route,
                        "/app.js"
                            | "/reader.js"
                            | "/mobile.css"
                            | "/purify.js"
                            | "/wide.js"
                            | "/wide.css"
                    ))));
    let mut cookie = None;
    let mut streamed = false;
    // The diagram renderer and its scripts: public, before any sign-in. They hold no document, and
    // a sealed frame sends no credentials.
    let asset = listener
        .documents
        .then(|| {
            let ancestors: Vec<&str> = listener
                .landings
                .terminal
                .as_deref()
                .map(|v| v.trim_end_matches('/'))
                .into_iter()
                .collect();
            let origin = listener.landings.documents.trim_end_matches('/');
            mdweb::asset(&req.method, &req.path, origin, &ancestors)
        })
        .flatten();
    let reply = if route == "/manifest.webmanifest" && req.method == "GET" && !listener.documents {
        let dark = mobile::parameter(&req.path, "appearance").as_deref() == Some("dark");
        let ground = if dark { "#2F3033" } else { "#EFF0F1" };
        let mut manifest: Value = serde_json::from_str(include_str!("web/manifest.webmanifest"))
            .expect("bundled web manifest is valid JSON");
        manifest["background_color"] = json!(ground);
        manifest["theme_color"] = json!(ground);
        let mut reply = docs::text(200, &manifest.to_string());
        reply.headers[0].1 = "application/manifest+json".into();
        reply
    } else if let Some(asset) = asset {
        asset
    } else if listener.documents && req.method != "GET" {
        docs::text(
            405,
            "The document service is GET only; use PCTL mobile for actions",
        )
    } else if listener.documents && (matches!(route, "/" | "/login") || shell_page) {
        mobile::redirect(listener.landings.terminal.as_deref(), &req.path)
    } else if let Some((ctype, body)) =
        app_asset.filter(|_| !listener.documents && req.method == "GET")
    {
        let mut reply = docs::text(200, "");
        reply.headers[0].1 = ctype.into();
        reply.body = body.to_vec();
        reply
    } else if public {
        let (ctype, body) = match route {
            "/login.js" => (
                "text/javascript; charset=utf-8",
                include_str!("web/docs-login.js"),
            ),
            "/theme-init.js" => (
                "text/javascript; charset=utf-8",
                include_str!("web/theme-init.js"),
            ),
            "/reader.js" => (
                "text/javascript; charset=utf-8",
                include_str!("web/reader.js"),
            ),
            "/mobile.css" => ("text/css; charset=utf-8", include_str!("web/mobile.css")),
            "/wide.js" => (
                "text/javascript; charset=utf-8",
                include_str!("web/wide.js"),
            ),
            "/wide.css" => ("text/css; charset=utf-8", include_str!("web/wide.css")),
            "/purify.js" => (
                "text/javascript; charset=utf-8",
                include_str!("../crates/mdweb/assets/purify.min.js"),
            ),
            _ if shell_page => ("text/html; charset=utf-8", PAGE),
            "/app.js" => ("text/javascript; charset=utf-8", SCRIPT),
            _ => ("text/css; charset=utf-8", STYLE),
        };
        let mut reply = docs::text(200, body);
        reply.headers[0].1 = ctype.into();
        if shell_page {
            cookie = tailnet_cookie(core, listener, sessions, &req, peer);
            let origin = if listener.landings.documents_configured {
                listener.landings.documents.trim_end_matches('/')
            } else {
                "'none'"
            };
            if let Some((_, value)) = reply
                .headers
                .iter_mut()
                .find(|(k, _)| *k == "Content-Security-Policy")
            {
                // `data:` images are the diagrams the sealed renderer draws (inert SVG pictures).
                *value =
                    format!("{CSP}; img-src 'self' data:; object-src 'none'; frame-src {origin}");
            }
        }
        reply
    } else if !listener.documents
        && req.method != "POST"
        && !(req.method == "GET"
            && (matches!(
                route,
                "/login" | "/themes.css" | "/api/gallery" | "/api/stream"
            ) || mobile::document_api(&req.path)))
    {
        docs::text(404, "not found")
    } else if let Some(reply) = write_refusal(&req, listener) {
        reply
    } else {
        let result = (|| -> Result<mdweb::Reply> {
            let store = devices::Store::new(&core.state);
            let now = timestamp();
            let cookie_id = device_cookie_id(&req);
            let cookie_hash = cookie_id.map(hash);
            // Recheck after the body too: revocation during a slow upload takes effect.
            let device = request_device(core, &req, listener, sessions, peer)?;
            let bearer = req
                .auth
                .as_ref()
                .is_some_and(|a| tokens.iter().any(|t| same(a.as_bytes(), t.as_bytes())));
            if let (Some(h), Some(_)) = (&cookie_hash, &device) {
                sessions
                    .lock()
                    .map_err(|_| anyhow::anyhow!("session cache unavailable"))?
                    .remember(h, Instant::now());
                cookie = cookie_id.map(|id| device_cookie(id, devices::AGE));
            }
            if route == "/login" && req.method == "GET" {
                // Opening a document (`?n=`) the page must run: it spends the code and lands there.
                let opening =
                    mobile::parameter(&req.path, "n").is_some_and(|n| mobile::page_route(&n));
                if device.is_some() && !opening {
                    let mut reply = docs::text(303, "");
                    // An explicit empty fragment prevents a redirect from inheriting the QR code.
                    reply.headers.push(("Location", "/#".into()));
                    return Ok(reply);
                }
                let mut reply = docs::text(200, include_str!("web/docs-login.html"));
                reply.headers[0].1 = "text/html; charset=utf-8".into();
                if let Some((_, csp)) = reply
                    .headers
                    .iter_mut()
                    .find(|(key, _)| *key == "Content-Security-Policy")
                {
                    csp.push_str("; img-src 'self'");
                }
                return Ok(reply);
            }
            if route == "/api/login" && req.method == "POST" {
                let value: Value = serde_json::from_slice(&req.body)?;
                let code = value["code"].as_str().unwrap_or("");
                // Where the person was going (Open in browser): only a page of this listener.
                let next = value["next"]
                    .as_str()
                    .filter(|n| mobile::page_route(n))
                    .unwrap_or("/");
                if !code.is_empty() && header(&req, "x-pctl") != Some("1") {
                    return Ok(docs::text(403, "X-PCTL required for login codes"));
                }
                if device.is_some() {
                    // The code did its job here: nobody else may use it within the minute.
                    if !code.is_empty() {
                        sessions
                            .lock()
                            .map_err(|_| anyhow::anyhow!("code cache unavailable"))?
                            .codes
                            .take_hash(&hash(code), Instant::now());
                    }
                    remember_node(&store, listener, sessions, peer, now)?;
                    return Ok(json_reply(
                        200,
                        json!({"landing":format!("{}{next}",listener.origin)}),
                    ));
                }
                let accepted = !code.is_empty()
                    && sessions
                        .lock()
                        .map_err(|_| anyhow::anyhow!("code cache unavailable"))?
                        .codes
                        .take_hash(&hash(code), Instant::now());
                if !bearer && !accepted {
                    return Ok(unauthorized(if code.is_empty() {
                        "Access token refused"
                    } else {
                        "This QR was already used or has expired; make a new one with ctrl+b Q"
                    }));
                }
                if device.is_none() {
                    let id = secret();
                    store.register(
                        &hash(&id),
                        header(&req, "user-agent").unwrap_or("Browser"),
                        now,
                    )?;
                    sessions
                        .lock()
                        .map_err(|_| anyhow::anyhow!("session cache unavailable"))?
                        .remember(&hash(&id), Instant::now());
                    cookie = Some(device_cookie(&id, devices::AGE));
                }
                remember_node(&store, listener, sessions, peer, now)?;
                return Ok(json_reply(200, json!({"landing":next,"documents":"/"})));
            }
            if route == "/api/qr" && req.method == "POST" {
                if !bearer {
                    return Ok(unauthorized("bearer token required"));
                }
                let code = secret();
                sessions
                    .lock()
                    .map_err(|_| anyhow::anyhow!("code cache unavailable"))?
                    .codes
                    .issue_hash(hash(&code), Instant::now())?;
                return Ok(json_reply(
                    200,
                    json!({"url":format!("{}/login#c={code}",listener.origin),"expires":now+60}),
                ));
            }
            // The sign-in screen wears the app's theme: the palettes are not secret.
            if route == "/themes.css" && req.method == "GET" {
                return mobile::theme_css(core);
            }
            if !bearer && device.is_none() {
                if listener.documents {
                    return Ok(docs::text(
                        401,
                        "Sign in through PCTL mobile before opening original content",
                    ));
                }
                return Ok(unauthorized("unauthorized"));
            }
            if route == "/api/logout" && req.method == "POST" {
                if let Some(d) = device {
                    store.revoke(Some(&d.id), now)?;
                }
                if let Some(h) = &cookie_hash {
                    sessions
                        .lock()
                        .map_err(|_| anyhow::anyhow!("session cache unavailable"))?
                        .active
                        .remove(h);
                }
                cookie = Some(device_cookie("", 0));
                return Ok(json_reply(200, json!({})));
            }
            if route == "/api/mobile-config" && req.method == "POST" {
                return Ok(json_reply(
                    200,
                    json!({"isolated":listener.landings.documents_configured.then_some(&listener.landings.documents), "hostname":crate::bridge::hostname()}),
                ));
            }
            if route == "/api/documents-link" {
                return Ok(json_reply(
                    200,
                    json!({"url":"/","documents":"/","terminal":listener.landings.terminal}),
                ));
            }
            if listener.documents {
                let origins: Vec<&str> = listener
                    .landings
                    .terminal
                    .as_deref()
                    .map(|v| v.trim_end_matches('/'))
                    .into_iter()
                    .collect();
                let action = route.rsplit('/').next().unwrap_or("");
                if !matches!(action, "raw" | "page") || !mobile::document_api(&req.path) {
                    Ok(docs::text(404, "original content only"))
                } else {
                    Ok(docs::framed_route(core, &req, &origins))
                }
            } else if req.method == "GET" && route == "/api/gallery" {
                Ok(mobile::gallery(core, &req).unwrap_or_else(|_| json_reply(400,json!({"error":"Gallery unavailable; check the filters and saved computer's PCTL version"}))))
            } else if req.method == "GET" && route == "/api/stream" {
                let who = device.as_ref().map_or("token", |d| d.id.as_str());
                if req
                    .path
                    .split_once('?')
                    .is_some_and(|(_, q)| q.split('&').any(|p| p == "updates=1"))
                {
                    updates.open(
                        core,
                        s,
                        who,
                        UpdateTarget {
                            agent: mobile::parameter(&req.path, "agent").unwrap_or_default(),
                            run: mobile::parameter(&req.path, "run").unwrap_or_default(),
                            frames: mobile::parameter(&req.path, "frames").as_deref() != Some("0"),
                        },
                        mobile::parameter(&req.path, "catalogs").as_deref() == Some("1"),
                    )?;
                } else {
                    wide::open(core, pages, s, who, &updates.devices)?;
                }
                streamed = true;
                Ok(docs::text(200, ""))
            } else if req.method == "POST" && route == "/api/stream-target" {
                let who = device.as_ref().map_or("token", |d| d.id.as_str());
                let value: Value = serde_json::from_slice(&req.body).unwrap_or_default();
                Ok(match updates.target(who, &value) {
                    Ok(value) => json_reply(200, value),
                    Err(_) => json_reply(400, json!({"error":"stream unavailable; reconnect"})),
                })
            } else if req.method == "POST" && route == "/api/bridge" {
                let who = device.as_ref().map_or("token", |d| d.id.as_str());
                let v: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
                Ok(
                    match wide::api(core, pages, who, listener.allow_shell, &v) {
                        Ok(v) => json_reply(200, v),
                        Err(e) => {
                            let m = format!("{e:#}");
                            json_reply(
                                400,
                                json!({"error": m, "error_code": crate::error_code(&m)}),
                            )
                        }
                    },
                )
            } else if mobile::document_api(&req.path) {
                Ok(mobile::document(core, &req))
            } else if req.method == "POST" && route.starts_with("/api/") {
                let request: Value = serde_json::from_slice(&req.body).unwrap_or_default();
                let catalog = if request["machine"].as_str().is_none_or(str::is_empty) {
                    match route {
                        "/api/sessions" => Some("sessions"),
                        "/api/projects" => Some("projects"),
                        "/api/documents" => Some("documents"),
                        _ => None,
                    }
                } else {
                    None
                };
                let version = catalog.map(|_| updates.catalog_version());
                let principal = if let Some(device) = &device {
                    format!("device:{}", device.id)
                } else {
                    format!(
                        "token:{}",
                        hash(
                            req.auth
                                .as_deref()
                                .context("authenticated bearer token missing")?
                        )
                    )
                };
                let authority = mobile::ReadAuthority {
                    principal,
                    scope: hash(&json!({"expected":request.get("expected"),"allow_shell":listener.allow_shell,
                        "agent":std::env::var("PCTL_AGENT_ID").ok(),"run":std::env::var("PCTL_RUN_ID").ok()}).to_string()),
                };
                let (code, v) = api(
                    core,
                    &req.path,
                    &req.body,
                    listener.allow_shell,
                    tokens.first().map(String::as_str),
                    // Only a paired device or the token holder gets here.
                    device.as_ref().map_or("token", |d| d.id.as_str()),
                    Some(mobile::ReadAccess {
                        connections: &listener.conversations,
                        authority: &authority,
                    }),
                );
                let mut reply = json_reply(code, v);
                if let Some(kind) = catalog {
                    if code == 200 && header(&req, "x-pctl-catalog-read") == Some("1") {
                        updates.catalog_read(kind);
                    }
                    if code == 200
                        && let Some(version) = version
                    {
                        reply.headers.push(("X-PCTL-Catalog-Version", version));
                    }
                }
                Ok(reply)
            } else {
                Ok(docs::text(404, "not found"))
            }
        })();
        result.unwrap_or_else(|_| {
            json_reply(503, json!({"error":"login or device service unavailable"}))
        })
    };
    // An opened stream wrote its own head and goes on in its thread.
    if !streamed {
        let _ = write_reply(s, &reply, cookie.as_deref());
    }
    (reply.status, what)
}

/// Serve until killed. API input is bounded by a shared header/body deadline and eight handlers.
fn bind(listen: &str) -> Result<TcpListener> {
    let addr: SocketAddr = listen.parse().context("--listen must be IP:PORT")?;
    if !listen_allowed(addr.ip()) {
        bail!(
            "refused: listen only on loopback or an address in Tailscale's IPv4 or IPv6 ranges, not {}",
            addr.ip()
        );
    }
    TcpListener::bind(addr).with_context(|| format!("bind {addr}"))
}

pub fn run(
    core: &Core,
    listen: Option<&str>,
    token_file: Option<&Path>,
    allow_shell: bool,
    docs_listen: Option<&str>,
) -> Result<()> {
    if std::env::var_os("PCTL_WEB_RESUMED").is_some() {
        crate::reap_inherited_children(Duration::from_secs(130));
    }
    core.sweep_temps();
    crate::view::export_env(core);
    let config = docs::Config::load();
    let token_file = token_file.or(config.terminal_token_file.as_deref());
    if config.ignored_docs_token_file {
        eprintln!("{}", docs::IGNORED_DOCS_TOKEN);
    }
    let docs_enabled = docs_listen.is_some();
    ensure!(
        listen.is_some() || docs_enabled,
        "name --listen or --docs-listen"
    );
    let terminal = if let Some(listen) = listen {
        let token = token_file.context("--token-file required with --listen")?;
        read_token(token)?;
        Some((bind(listen)?, token))
    } else {
        None
    };
    let documents = if docs_enabled {
        let token = token_file.context("token_file required with --docs-listen")?;
        read_token(token)?;
        Some((
            bind(
                docs_listen
                    .or(config.listen.as_deref())
                    .unwrap_or("127.0.0.1:8081"),
            )?,
            token,
        ))
    } else {
        None
    };
    let configured_origin = |listen: &str| -> Result<String> {
        let addr: SocketAddr = listen
            .parse()
            .context("configured web listener must be IP:PORT")?;
        ensure!(
            listen_allowed(addr.ip()),
            "configured web listener must be loopback or tailnet"
        );
        Ok(format!("http://{addr}/"))
    };
    let documents_url = match &documents {
        Some((listener, _)) => format!("http://{}/", listener.local_addr()?),
        None => configured_origin(config.listen.as_deref().unwrap_or("127.0.0.1:8081"))?,
    };
    let terminal_url = match &terminal {
        Some((listener, _)) => Some(format!("http://{}/", listener.local_addr()?)),
        None => config
            .terminal_listen
            .as_deref()
            .map(configured_origin)
            .transpose()?,
    };
    let landings = Landings {
        documents_configured: documents.is_some() || config.listen.is_some(),
        documents: documents_url,
        terminal: terminal_url,
    };
    let mut restart_args = Vec::new();
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--listen" | "--docs-listen") => {
                args.next();
            }
            Some(value)
                if value.starts_with("--listen=") || value.starts_with("--docs-listen=") => {}
            _ => restart_args.push(arg),
        }
    }
    for (option, address) in [("--listen", &terminal), ("--docs-listen", &documents)] {
        if let Some((listener, _)) = address {
            restart_args.extend([option.into(), listener.local_addr()?.to_string().into()]);
        }
    }
    std::thread::scope(|scope| -> Result<()> {
        let (_update_stop, update_wait) = mpsc::channel::<()>();
        scope.spawn(move || {
            while matches!(
                update_wait.recv_timeout(Duration::from_secs(1)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                if !crate::build::own_executable_available()
                    && let Some(own) = crate::build::own_executable()
                    && own.resolved_path.is_file()
                {
                    let error = crate::child_command(&own.resolved_path)
                        .args(&restart_args)
                        .env("PCTL_WEB_RESUMED", "1")
                        .exec();
                    eprintln!("web restart after binary change failed: {error}");
                }
            }
        });
        let landings = &landings;
        let terminal = terminal
            .map(|(l, t)| scope.spawn(move || serve(core, l, t, allow_shell, false, landings)));
        let documents =
            documents.map(|(l, t)| scope.spawn(move || serve(core, l, t, false, true, landings)));
        for task in terminal.into_iter().chain(documents) {
            task.join()
                .map_err(|_| anyhow::anyhow!("web handler failed"))??;
        }
        Ok(())
    })
}

fn serve(
    core: &Core,
    l: TcpListener,
    token_file: &Path,
    allow_shell: bool,
    documents: bool,
    landings: &Landings,
) -> Result<()> {
    let core = core.for_web(allow_shell);
    let core = &core;
    let listener = Listener {
        conversations: mobile::ConversationRemotes::default(),
        token_file,
        tailnet_owner: l.local_addr().is_ok_and(|a| tailnet::is_tailnet(a.ip()))
            || docs::testing() && docs::Config::load().tailnet_owner == Some(true),
        allow_shell,
        documents,
        landings,
        origin: {
            let origin = format!("http://{}", l.local_addr()?);
            origin.strip_suffix(":80").unwrap_or(&origin).to_owned()
        },
    };
    if listener.tailnet_owner && tailnet::cli().is_none() {
        eprintln!(
            "pctl web: no tailscale CLI found on PATH or in its install locations; Tailscale peers must pair until it is installed and pctl web restarts"
        );
    }
    let sessions = Mutex::new(Sessions::default());
    let pages = Arc::new(wide::Pages::default());
    let updates = Arc::new(Updates::default());
    let active = AtomicUsize::new(0);
    let waiting = AtomicUsize::new(0);
    let (tx, rx) = mpsc::sync_channel::<(TcpStream, Instant)>(HANDLERS);
    let rx = Mutex::new(rx);
    std::thread::scope(|scope| -> Result<()> {
        let (_cleanup_stop, cleanup_wait) = mpsc::channel::<()>();
        if !documents {
            scope.spawn(move || {
                loop {
                    if let Err(error) = crate::bridge::cleanup_uploads(core) {
                        eprintln!("attachment cleanup failed: {error:#}");
                    }
                    match cleanup_wait.recv_timeout(Duration::from_secs(60 * 60)) {
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        _ => break,
                    }
                }
            });
        }
        for _ in 0..HANDLERS {
            let (rx, sessions, active, listener, pages, updates) =
                (&rx, &sessions, &active, &listener, &pages, &updates);
            scope.spawn(move || {
                loop {
                    let connection = match rx.lock() {
                        Ok(rx) => rx.recv(),
                        Err(_) => break,
                    };
                    let Ok((mut s, deadline)) = connection else {
                        break;
                    };
                    let (code, what) =
                        handle(core, listener, sessions, pages, updates, &mut s, deadline);
                    eprintln!("{} {what} {code}", crate::now());
                    active.fetch_sub(1, Ordering::AcqRel);
                }
            });
        }
        println!(
            "{}",
            if documents {
                json!({"docs_listening":l.local_addr()?.to_string()})
            } else {
                json!({"listening":l.local_addr()?.to_string()})
            }
        );
        std::io::stdout().flush()?;
        for c in l.incoming() {
            let Ok(s) = c else { continue };
            if waiting
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    (n < WAITERS).then_some(n + 1)
                })
                .is_err()
            {
                continue;
            }
            let (tx, active, waiting) = (tx.clone(), &active, &waiting);
            scope.spawn(move || {
                let mut s = s;
                if !first_byte(&s) {
                    waiting.fetch_sub(1, Ordering::AcqRel);
                    return;
                }
                let _ = s.set_write_timeout(Some(Duration::from_secs(1)));
                let until = Instant::now() + BUSY_WAIT;
                let handler = loop {
                    let got = active.try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                        (n < HANDLERS).then_some(n + 1)
                    });
                    if got.is_ok() || Instant::now() >= until {
                        break got.is_ok();
                    }
                    std::thread::sleep(Duration::from_millis(10));
                };
                waiting.fetch_sub(1, Ordering::AcqRel);
                if !handler {
                    reject(&mut s, 503, b"busy", Instant::now() + REQUEST_TIMEOUT);
                } else if tx.send((s, Instant::now() + REQUEST_TIMEOUT)).is_err() {
                    active.fetch_sub(1, Ordering::AcqRel);
                }
            });
        }
        drop(tx);
        Ok(())
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn hermes_transcript_changes_notify_only_sessions_using_that_store() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path().join("s"), "missing-tmux".into()).unwrap();
        let project = core.register_project("my-project", dir.path()).unwrap();
        let agents: Vec<_> = ["first", "second"]
            .into_iter()
            .map(|name| {
                let mut agent = core
                    .register_agent(
                        &project.id,
                        name,
                        dir.path(),
                        vec![
                            "env".into(),
                            format!("HERMES_HOME={}", dir.path().join(name).display()),
                            "hermes".into(),
                            "chat".into(),
                            "--tui".into(),
                        ],
                        "generic",
                    )
                    .unwrap();
                agent.set_conversation(Some(format!("pctl-{name}")));
                agent
            })
            .collect();
        let paths = transcript_paths(&agents, &[]);
        for (name, agent) in ["first", "second"].into_iter().zip(&agents) {
            for file in ["state.db", "state.db-wal"] {
                let path = dir.path().join(name).join(file);
                assert!(
                    paths.contains(&path),
                    "watch {} before it exists",
                    path.display()
                );
                assert_eq!(
                    transcript_agents(&agents, &path).as_slice(),
                    std::slice::from_ref(&agent.id),
                );
            }
        }
    }

    #[test]
    fn catalog_versions_order_api_reads_and_shared_snapshots() {
        let updates = Arc::new(Updates::default());
        let api_read = updates.catalog_version();
        let (epoch, first) = api_read.rsplit_once(':').unwrap();
        let first = first.parse::<u64>().unwrap();
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let updates = updates.clone();
                std::thread::spawn(move || {
                    (0..25)
                        .map(|_| updates.catalog_version())
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let versions: Vec<_> = workers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect();
        let numbers: std::collections::HashSet<_> = versions
            .iter()
            .map(|version| {
                let (other, number) = version.rsplit_once(':').unwrap();
                assert_eq!(other, epoch);
                let number = number.parse::<u64>().unwrap();
                assert!(number > first);
                number
            })
            .collect();
        assert_eq!(numbers.len(), 100);
        let snapshot = updates.catalog_version();
        let number = snapshot.rsplit_once(':').unwrap().1.parse::<u64>().unwrap();
        assert!(numbers.iter().all(|n| *n < number));
    }

    #[test]
    fn catalog_frames_preserve_catalog_handler_values() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path().join("s"), "missing-tmux".into()).unwrap();
        let project = core.register_project("my-project", dir.path()).unwrap();
        core.register_agent(
            &project.id,
            "my-agent",
            dir.path(),
            vec!["bash".into()],
            "generic",
        )
        .unwrap();
        let document = dir.path().join("note.md");
        std::fs::write(&document, "# Synthetic note\n").unwrap();
        core.doc_show(
            &document,
            Some("한글 \"quoted\""),
            None,
            Some("my-project"),
            None,
        )
        .unwrap();
        let updates = Updates::default();
        for (kind, route) in [
            ("sessions", "/api/sessions"),
            ("projects", "/api/projects"),
            ("documents", "/api/documents"),
        ] {
            let (code, value) = api(&core, route, br#"{"all":true}"#, false, None, "test", None);
            assert_eq!(code, 200);
            let version = updates.catalog_version();
            let frame = UpdateCatalog::new(kind, &value, &version);
            let payload = frame
                .wire
                .strip_prefix("event: catalog\ndata: ")
                .unwrap()
                .trim();
            let decoded: Value = serde_json::from_str(payload).unwrap();
            assert_eq!(decoded["kind"], kind);
            assert_eq!(decoded["version"], version);
            assert_eq!(decoded["value"], value);
        }
    }

    fn delegated_creation_child(agent: Option<&str>, run: Option<&str>) {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path().join("s"), "tmux".into()).unwrap();
        let mut command = crate::child_command(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "web::tests::delegated_creation_cannot_skip_the_listener_permission",
                "--nocapture",
            ])
            .env_remove("PCTL_AGENT_ID")
            .env_remove("PCTL_RUN_ID");
        if let Some(agent) = agent {
            command.env("PCTL_AGENT_ID", agent);
        }
        if let Some(run) = run {
            command.env("PCTL_RUN_ID", run);
        }
        let output = core.command_output(&mut command, None).unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(stdout.contains("1 passed; 0 failed"), "{stdout}");
    }

    #[test]
    fn delegated_creation_ignores_inherited_caller_context() {
        for agent in [None, Some("ambient-agent")] {
            for run in [None, Some("ambient-run")] {
                println!("caller environment: agent={agent:?}, run={run:?}");
                delegated_creation_child(agent, run);
            }
        }
    }

    // A helper-backed route has no route-specific creation check.
    pub(super) fn delegated_shell(core: &Core, v: &Value) -> Result<Value> {
        core.session_add(
            "delegated-shell",
            Path::new(v["cwd"].as_str().unwrap()),
            Some("test-project"),
            vec!["/bin/sleep".into(), "600".into()],
            None,
            None,
            None,
            None,
            None,
        )
    }

    #[test]
    fn delegated_creation_cannot_skip_the_listener_permission() {
        // Keep this web permission check independent of the CLI caller running cargo test.
        if ["PCTL_AGENT_ID", "PCTL_RUN_ID"]
            .iter()
            .any(|key| std::env::var_os(key).is_some())
        {
            delegated_creation_child(None, None);
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path().join("s"), "tmux".into()).unwrap();
        let body = json!({"cwd": dir.path()}).to_string();
        let (status, answer) = api(
            &core,
            "/api/test-delegated-shell",
            body.as_bytes(),
            false,
            None,
            "test-device",
            None,
        );
        let _ = core.tm(&["kill-server"]);
        let registry = core.registry().unwrap();
        assert_eq!(status, 400, "{answer}");
        assert!(
            answer["error"].as_str().unwrap().contains("--allow-shell"),
            "{answer}"
        );
        assert!(
            registry.agents.is_empty(),
            "a refused request registered a session"
        );
        assert!(
            registry.projects.is_empty(),
            "a refused request registered a project"
        );
    }

    #[test]
    fn web_creation_permission_is_scoped_and_survives_cloning() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path().join("s"), "tmux".into()).unwrap();
        let project = core.register_project("test-project", dir.path()).unwrap();
        let denied = core.for_web(false);
        for caller in [denied.clone(), denied.for_web(true)] {
            let error = caller
                .register_agent(
                    &project.id,
                    "refused",
                    dir.path(),
                    vec!["/bin/sh".into()],
                    "generic",
                )
                .unwrap_err();
            assert!(error.to_string().contains("--allow-shell"), "{error}");
        }
        assert!(core.registry().unwrap().agents.is_empty());
        for (caller, name) in [
            (core.clone(), "native-shell"),
            (core.for_web(true), "allowed-shell"),
        ] {
            caller
                .register_agent(
                    &project.id,
                    name,
                    dir.path(),
                    vec!["/bin/sh".into()],
                    "generic",
                )
                .unwrap();
        }
        for harness in ["claude", "codex", "opencode"] {
            denied
                .register_agent(
                    &project.id,
                    harness,
                    dir.path(),
                    vec![harness.into()],
                    "generic",
                )
                .unwrap();
        }
        assert_eq!(core.registry().unwrap().agents.len(), 5);
    }

    #[test]
    fn web_start_and_restart_of_a_shell_follow_the_shell_rule() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path().join("s"), "tmux".into()).unwrap();
        let project = core.register_project("test-project", dir.path()).unwrap();
        core.register_agent(
            &project.id,
            "sh",
            dir.path(),
            vec!["/bin/sh".into()],
            "generic",
        )
        .unwrap();
        for path in ["/api/session-start", "/api/session-restart"] {
            let (status, answer) = api(
                &core,
                path,
                br#"{"name":"sh"}"#,
                false,
                None,
                "test-device",
                None,
            );
            assert_eq!(status, 400, "{path}: {answer}");
            assert!(
                answer["error"].as_str().unwrap().contains("--allow-shell"),
                "{path}: {answer}"
            );
        }
        assert!(
            core.registry().unwrap().runs.is_empty(),
            "a refused start started the shell"
        );
        let (_, answer) = api(
            &core,
            "/api/session-start",
            br#"{"name":"sh"}"#,
            true,
            None,
            "test-device",
            None,
        );
        let _ = core.tm(&["kill-server"]);
        assert!(!answer.to_string().contains("--allow-shell"), "{answer}");
    }

    /// Every phone route is served through the same caller-scoped Core.
    #[test]
    fn every_phone_route_is_listed() {
        let src = include_str!("web.rs");
        let body = &src[src.find("fn api(").expect("api")..];
        let body = &body[..body[1..].find("\nstruct ").expect("end of api")];
        for part in body.split('"').skip(1).step_by(2) {
            if part.starts_with("/api/") {
                assert!(ROUTES.contains(&part), "{part} is not in ROUTES");
            }
        }
    }
    #[test]
    fn framing_and_origin_checks_fail_closed() {
        for raw in [
            "POST /api/login HTTP/1.1\r\nContent-Length: 0\r\nContent-Length: 0\r\n\r\n",
            "POST /api/login HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n",
        ] {
            assert!(read_request(&mut raw.as_bytes()).is_err());
        }
        let req = read_request(
            &mut b"POST / HTTP/1.1\r\nOrigin: http://127.0.0.1:8081\r\n\r\n".as_slice(),
        )
        .unwrap();
        assert!(!origin_ok(&req, "http://127.0.0.1:8080"));
        assert!(origin_ok(&req, "http://127.0.0.1:8081"));
        let req = read_request(
            &mut b"POST / HTTP/1.1\r\nOrigin: http://127.0.0.1:8080\r\nOrigin: http://evil\r\n\r\n"
                .as_slice(),
        )
        .unwrap();
        assert!(!origin_ok(&req, "http://127.0.0.1:8080"));
    }

    #[test]
    fn sessions_expire_and_stay_bounded() {
        let mut sessions = Sessions::default();
        let start = Instant::now();
        sessions.remember("one", start);
        for n in 0..MAX_SESSIONS {
            sessions.remember(&n.to_string(), start);
        }
        assert_eq!(sessions.active.len(), MAX_SESSIONS);
        sessions.remember("last", start + IDLE_TIMEOUT);
        assert_eq!(sessions.active.len(), 1);
    }

    #[test]
    fn log_omits_queries_escapes_controls_and_caps_length() {
        assert_eq!(
            log_target("POST", "/api/sessions?secret=yes"),
            "POST /api/sessions"
        );
        let target = log_target("GET\t", "/x\r\n\u{1b}");
        assert!(!target.chars().any(char::is_control));
        assert!(target.contains("\\r\\n"));
        assert!(log_target("GET", &"x".repeat(10000)).len() <= 1024);
    }

    #[test]
    fn listen_only_on_loopback_or_tailscale() {
        use std::net::Ipv4Addr;

        for ok in [
            IpAddr::from(Ipv4Addr::LOCALHOST),
            Ipv4Addr::new(100, 64, 0, 1).into(),
            Ipv4Addr::new(100, 101, 2, 3).into(),
            Ipv4Addr::new(100, 127, 255, 254).into(),
            "::1".parse().unwrap(),
            "fd7a:115c:a1e0::1".parse().unwrap(),
        ] {
            assert!(listen_allowed(ok), "{ok}");
        }
        for no in [
            "0.0.0.0",
            "::",
            "192.168.1.5",
            "10.0.0.1",
            "100.63.0.1",
            "100.128.0.1",
            "8.8.8.8",
            "fd7a:115c:a1e1::1",
        ] {
            assert!(!listen_allowed(no.parse().unwrap()), "{no}");
        }
    }
    #[test]
    fn token_file_must_be_private_and_long() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("pctl-web-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("t");
        std::fs::write(&f, format!("{}\n", "a".repeat(40))).unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_token(&f).unwrap_err().to_string().contains("0600"));
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_token(&f).unwrap(), "a".repeat(40));
        std::fs::write(&f, "short").unwrap();
        assert!(read_token(&f).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }
    #[test]
    fn request_parsing_and_limits() {
        let raw = b"POST /api/prompt HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer abc\r\nContent-Length: 4\r\n\r\nbodyEXTRA";
        let r = read_request(&mut &raw[..]).unwrap();
        assert_eq!(
            (
                r.method.as_str(),
                r.path.as_str(),
                r.auth.as_deref(),
                &r.body[..]
            ),
            ("POST", "/api/prompt", Some("abc"), &b"body"[..])
        );
        let big = format!(
            "POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY + 1
        );
        assert!(read_request(&mut big.as_bytes()).is_err());
        let payload = "a".repeat(MAX_BODY + 1);
        let upload = format!(
            "POST /api/upload HTTP/1.1\r\nContent-Length: {}\r\n\r\n{payload}",
            payload.len()
        );
        assert_eq!(
            read_request(&mut upload.as_bytes()).unwrap().body.len(),
            MAX_BODY + 1
        );
        for path in ["/api/prompt", "/api/bridge", "/api/upload?extra=1"] {
            let raw = format!(
                "POST {path} HTTP/1.1\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            );
            assert!(read_request(&mut raw.as_bytes()).is_err());
        }
        let long = format!("GET /{} HTTP/1.1\r\n\r\n", "a".repeat(MAX_HEAD as usize));
        assert!(read_request(&mut long.as_bytes()).is_err());
        assert!(same(b"token", b"token") && !same(b"token", b"tokem") && !same(b"tok", b"token"));
    }
}
