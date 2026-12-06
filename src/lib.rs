//! Shared registry, observation and guarded control core. Agent output stays in native tmux panes.
use anyhow::{Context, Result, bail, ensure};
use fs2::FileExt;
pub use mdv::process::command as child_command;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;
/// The version with the source commit it was built from, e.g. `0.8.0 (39a1745)`.
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("PCTL_COMMIT"), ")");

pub mod action;
pub mod app;
mod atomic;
mod backend;
pub mod bridge;
pub mod build;
pub mod clipboard;
pub mod collaboration;
mod composing;
pub mod context;
pub mod control;
mod conversation;
pub mod docs;
pub mod feedback;
pub mod find;
pub mod foreground;
pub mod help;
pub mod hooks;
pub mod human;
pub mod jobs;
pub mod layouts;
pub mod machine;
pub mod memory;
mod memory_packet;
pub mod notes;
pub mod notify;
pub mod orchestration;
pub mod place;
pub mod poh;
pub mod policy;
mod project_main;
pub mod refresh;
mod rollout;
mod server_start;
pub mod session;
pub mod tell;
pub mod tellq;
pub mod theme;
pub mod update;
pub mod upgrade;
pub mod view;
pub mod web;
pub mod worktree;

/// Select the session runtime before constructing the tmux core.
pub fn herdr_runtime() -> Result<bool> {
    match std::env::var("PCTL_RUNTIME").ok().as_deref() {
        Some("herdr") => return Ok(true),
        Some("tmux") => return Ok(false),
        Some(_) => bail!("PCTL_RUNTIME must be herdr or tmux"),
        None => {}
    }
    let text = match app::keys::config_path() {
        Some(path) => match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        },
        None => return Ok(false),
    };
    Ok(app::keys::section(&text, "runtime")
        .iter()
        .any(|(key, value)| key == "herdr" && value == "true"))
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn id() -> String {
    Uuid::new_v4().to_string()
}
/// Mask a credential before formatting an untrusted response or diagnostic.
pub fn redact_credential(text: &str, credential: &str) -> String {
    if credential.is_empty() {
        text.to_string()
    } else {
        text.replace(credential, "[redacted]")
    }
}

thread_local! {
    /// How long an action of this thread waits for another action on the same session
    /// (milliseconds; a test shortens it).
    pub(crate) static OP_WAIT_MS: std::cell::Cell<u64> = const { std::cell::Cell::new(10_000) };
    /// The sessions whose operation lock this thread holds.
    static OPS: std::cell::RefCell<std::collections::HashSet<String>> = std::cell::RefCell::new(Default::default());
}

/// Held for the length of one action on one session (`Core::op_lock`).
pub(crate) struct OpGuard {
    agent: Option<String>,
    _file: Option<File>,
}

impl Drop for OpGuard {
    fn drop(&mut self) {
        if let Some(agent) = &self.agent {
            OPS.with_borrow_mut(|held| held.remove(agent));
        }
    }
}

#[derive(Debug)]
struct AdmissionChanged;
impl std::fmt::Display for AdmissionChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "registry or orchestration policy changed during admission; nothing started; ask again",
        )
    }
}
impl std::error::Error for AdmissionChanged {}

/// Lock `f` exclusively, waiting at most `wait`; false when it stayed busy. A busy lock is waited
/// for by the kernel (a blocking lock on a duplicate handle), not by polling, so a holder that takes
/// it again at once cannot starve the waiter. On a timeout the waiter's handle goes when it gets
/// the lock, which then goes with it.
pub fn lock_within(f: &File, wait: Duration) -> Result<bool> {
    match f.try_lock_exclusive() {
        Ok(()) => return Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        Err(error) => return Err(error.into()),
    }
    let dup = f.try_clone()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(dup.lock_exclusive().map_err(anyhow::Error::from));
    });
    match rx.recv_timeout(wait) {
        Ok(result) => result.map(|()| true),
        Err(_) => Ok(false),
    }
}

pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Never follow a symlink or change another user's permissions during migration.
pub(crate) fn private_path(path: &Path, directory: bool) -> std::io::Result<()> {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    let m = fs::symlink_metadata(path)?;
    if m.uid() != unsafe { geteuid() } || if directory { !m.is_dir() } else { !m.is_file() } {
        return Err(std::io::Error::other(
            "private path must be an owned regular file or directory",
        ));
    }
    let mode = if directory { 0o700 } else { 0o600 };
    if m.permissions().mode() & 0o777 != mode {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}
fn private_dir(path: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    private_path(path, true)
}
fn private_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if path.symlink_metadata().is_ok() {
        private_path(path, false)?;
    }
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?
        .write_all(bytes)
}
fn migrate_private_tree(path: &Path) -> std::io::Result<()> {
    private_path(path, true)?;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            migrate_private_tree(&entry.path())?;
        } else {
            private_path(&entry.path(), false)?;
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Project {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_agent_id: Option<String>,
    pub id: String,
    pub name: String,
    pub root: String,
    #[serde(default, flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Agent {
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub cwd: String,
    pub argv: Vec<String>,
    pub adapter: String,
    #[serde(default = "native_input")]
    pub input_mode: String,
    /// Harness conversation ID (Claude session, Codex thread); starts resume it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
    #[serde(default)]
    pub protected: bool,
    /// Set when `session add --worktree` created the session's git worktree (cwd).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<worktree::Worktree>,
    /// The session that ran `session add` for this one (its `PCTL_AGENT_ID`), so a main that
    /// started a worker in another project may still close it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_by: Option<String>,
    /// `session add --task`: the absolute task file of the session's one first prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// `session add --read`: absolute documents that first prompt names, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read: Vec<String>,
    /// When it was registered (none for one from before this was recorded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registered_at: Option<u64>,
    #[serde(default, flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}
impl Agent {
    /// Store (or forget) the conversation, and which harness it belongs to: an id kept after the
    /// profile moved to another harness is no use to it.
    pub fn set_conversation(&mut self, id: Option<String>) {
        let harness = session::harness(&self.argv);
        self.conversation = id;
        if self.conversation.is_some() && !harness.is_empty() {
            self.extra
                .insert("conversation_harness".into(), harness.into());
        } else {
            self.extra.remove("conversation_harness");
        }
    }
    /// The harness a stored conversation was recorded for, when that is not this profile's harness.
    pub fn conversation_foreign(&self) -> Option<&str> {
        let harness = session::harness(&self.argv);
        let recorded = self.extra.get("conversation_harness")?.as_str()?;
        (self.conversation.is_some() && !harness.is_empty() && recorded != harness)
            .then_some(recorded)
    }
    /// When the last run ended and began, for a session that has none now.
    pub fn last_run(&self) -> Option<(u64, u64)> {
        let v = self.extra.get("last_run")?;
        Some((v["started_at"].as_u64()?, v["ended_at"].as_u64()?))
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Run {
    pub id: String,
    pub agent_id: String,
    pub project_id: String,
    pub server_instance: String,
    pub session: String,
    pub pane: String,
    pub window: String,
    pub pid: String,
    pub process_start: String,
    pub started_at: u64,
    #[serde(default)]
    pub running_build: Option<build::Build>,
    /// Context used (percent) the first time the session read ready, and at the latest read. They
    /// are kept in `context.json` (`Core::contexts`), laid over the registry when it is read, and
    /// never written into it; a registry from before is still read.
    #[serde(default, skip_serializing)]
    pub context_at_start: Option<u8>,
    #[serde(default, skip_serializing)]
    pub context_now: Option<u8>,
    #[serde(default, flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Registry {
    pub schema_version: u32,
    pub server_instance: String,
    pub projects: Vec<Project>,
    /// The owner vector was explicitly ordered or seeded by a person.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub project_ordered: bool,
    pub agents: Vec<Agent>,
    pub runs: Vec<Run>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written_by: Option<String>,
    #[serde(default, flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}
impl Default for Registry {
    fn default() -> Self {
        Self {
            written_by: None,
            extra: Default::default(),
            schema_version: 1,
            server_instance: id(),
            projects: vec![],
            project_ordered: false,
            agents: vec![],
            runs: vec![],
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AgentView {
    pub agent: Agent,
    pub run: Option<Run>,
    pub process: String,
    pub task: String,
    pub evidence: String,
    pub observed_at: u64,
    pub guard_error: Option<String>,
    #[serde(default)]
    pub pending_messages: usize,
    #[serde(default)]
    pub report: Option<collaboration::ReportView>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Snapshot {
    pub projects: Vec<Project>,
    pub agents: Vec<AgentView>,
    pub connected: bool,
    pub error: Option<String>,
}
#[derive(Clone, Debug)]
struct Pane {
    session: String,
    window: String,
    pane: String,
    pid: String,
    dead: bool,
    exit: String,
    run: String,
    agent: String,
    project: String,
    in_mode: bool,
    synchronized: bool,
}
pub(crate) struct PreparedEnter {
    pane: String,
    agent: String,
    run: String,
    hold: Option<String>,
    front: String,
    control: Option<control::InputConnection>,
}
type PreparedWrite<'a> = (&'a PreparedEnter, Option<&'a session::InputRevision>);
const PANE_FORMAT: &str = "#{session_id}\t#{window_id}\t#{pane_id}\t#{pane_pid}\t#{pane_dead}\t#{pane_dead_status}\t#{@pctl_run}\t#{@pctl_agent}\t#{@pctl_project}\t#{pane_in_mode}\t#{synchronize-panes}";
fn parse_panes(s: &str) -> Result<Vec<Pane>> {
    s.lines()
        .filter(|l| !l.is_empty())
        .map(|l| {
            let p: Vec<_> = l.split('\t').collect();
            ensure!(
                p.len() == 11,
                "unexpected tmux snapshot format: {} fields in {:?}",
                p.len(),
                l.chars().take(240).collect::<String>()
            );
            Ok(Pane {
                session: p[0].into(),
                window: p[1].into(),
                pane: p[2].into(),
                pid: p[3].into(),
                dead: p[4] == "1",
                exit: p[5].into(),
                run: p[6].into(),
                agent: p[7].into(),
                project: p[8].into(),
                in_mode: p[9] != "0",
                synchronized: p[10] == "1" || p[10] == "on",
            })
        })
        .collect()
}
fn parse_snapshot_panes(output: &str, expected_instance: &str) -> Result<Vec<Pane>> {
    let (marker, rows) = output
        .split_once('\n')
        .context("server identity changed; controls locked (missing snapshot marker/panes)")?;
    let canonical = Uuid::parse_str(expected_instance)
        .context("server identity is not a valid UUID")?
        .hyphenated()
        .to_string();
    ensure!(
        canonical == expected_instance,
        "server identity is not a canonical UUID"
    );
    // Named option output uses tmux args_escape, unlike raw -v output. Requiring
    // this exact simple UUID line rejects escaped/newline marker suffixes.
    ensure!(
        marker == format!("@pctl_instance {expected_instance}"),
        "server identity changed"
    );
    let panes = parse_panes(rows)?;
    ensure!(!panes.is_empty(), "tmux snapshot contained no panes");
    Ok(panes)
}

/// UTC time as `2026-10-18T01:02:03Z`, for log lines.
pub(crate) fn utc_now() -> String {
    crate::child_command("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// Add a line to a log file (0600), and when the file is over `cap` bytes keep its newest half.
pub(crate) fn append_capped(path: &Path, line: &str, cap: u64) {
    use std::os::unix::fs::OpenOptionsExt;
    let _ = (|| -> std::io::Result<()> {
        if path.symlink_metadata().is_ok() {
            private_path(path, false)?;
        }
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        private_path(path, false)?;
        f.write_all(format!("{line}\n").as_bytes())?;
        if f.metadata()?.len() > cap {
            let bytes = fs::read(path)?;
            // Start at a line: a cut can fall in the middle of one.
            let keep = &bytes[bytes.len() - (cap / 2) as usize..];
            let keep = keep
                .iter()
                .position(|b| *b == b'\n')
                .map_or(&[][..], |i| &keep[i + 1..]);
            atomic::write(path, keep, 0o600, atomic::Flush::No)?;
        }
        Ok(())
    })();
}

#[derive(Clone, Debug)]
pub struct Core {
    pub state: PathBuf,
    pub tmux: PathBuf,
    /// Web listeners restrict their own clones; native and CLI callers may create shells.
    pub allow_shell_creation: bool,
}

impl Core {
    pub fn new(state: PathBuf, tmux: PathBuf) -> Result<Self> {
        private_dir(&state)?;
        let state = fs::canonicalize(state)?;
        ensure!(
            state.join("tmux.sock").as_os_str().len() < 104,
            "state path too long for a private Unix socket (use a shorter --state)"
        );
        let core = Self {
            state,
            tmux,
            allow_shell_creation: true,
        };
        let _lock = core.lock()?;
        // Under the registry lock; only PCTL-owned paths, never an arbitrary state sibling.
        for name in [
            "registry.json",
            "registry.lock",
            "machine-id",
            "docs.json",
            "refresh-observe.json",
            "refresh-observe.lock",
            "audit.jsonl",
            "audit.previous.jsonl",
            "orchestration.json",
            "tmux-control.log",
            "app.log",
            "app-machines.log",
            "tell.log",
        ] {
            let path = core.state.join(name);
            if path.exists() {
                private_path(&path, false)?;
            }
        }
        for name in ["launchers", "events", "drafts", "docs", "tell", "feedback"] {
            let path = core.state.join(name);
            if path.exists() {
                migrate_private_tree(&path)?;
            }
        }
        if !core.state.join("registry.json").exists() {
            core.save(&Registry::default())?;
        }
        Ok(core)
    }
    pub(crate) fn for_web(&self, allow_shell: bool) -> Self {
        Self {
            allow_shell_creation: self.allow_shell_creation && allow_shell,
            ..self.clone()
        }
    }
    fn lock_file(&self) -> Result<File> {
        let path = self.state.join("registry.lock");
        if path.symlink_metadata().is_ok() {
            private_path(&path, false)?;
        }
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(self.state.join("registry.lock"))?;
        private_path(&self.state.join("registry.lock"), false)?;
        Ok(f)
    }
    fn try_lock(&self) -> Result<Option<File>> {
        let f = self.lock_file()?;
        match f.try_lock_exclusive() {
            Ok(()) => Ok(Some(f)),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
    /// The operation lock of one session: every action that changes a session (start, stop,
    /// restart, remove, rename, end) holds it from the check of what it was decided on to its last
    /// step, so no other action on that session runs between them. It is taken before the registry
    /// lock, never inside it, and again by the same thread it costs nothing (an action that calls
    /// another on the same session).
    pub(crate) fn op_lock(&self, agent: &str) -> Result<OpGuard> {
        self.op_acquire(agent, true)
    }
    /// The same lock where the registry lock is already held (the `_locked` steps that start, stop
    /// or restart a run, and the restore): waiting there could deadlock with an action that holds
    /// the operation lock and wants the registry lock, so a session that is busy is refused.
    pub(crate) fn op_try(&self, agent: &str) -> Result<OpGuard> {
        self.op_acquire(agent, false)
    }
    fn op_acquire(&self, agent: &str, wait: bool) -> Result<OpGuard> {
        let free = OpGuard {
            agent: None,
            _file: None,
        };
        // Not a session id (a mistyped one): no session to lock, the action says so itself.
        if agent.is_empty() || !agent.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Ok(free);
        }
        if OPS.with_borrow(|held| held.contains(agent)) {
            return Ok(free);
        }
        let dir = self.state.join("ops");
        fs::create_dir_all(&dir)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(dir.join(format!("{agent}.lock")))?;
        let got = if wait {
            lock_within(&file, Duration::from_millis(OP_WAIT_MS.get()))?
        } else {
            file.try_lock_exclusive().is_ok()
        };
        ensure!(
            got,
            "busy: another action on this session is still running; ask again"
        );
        OPS.with_borrow_mut(|held| held.insert(agent.to_string()));
        Ok(OpGuard {
            agent: Some(agent.to_string()),
            _file: Some(file),
        })
    }
    fn lock(&self) -> Result<File> {
        let f = self.lock_file()?;
        // A Claude restart holds the lock ~2 s while the old process exits.
        ensure!(
            lock_within(&f, Duration::from_secs(5))?,
            "registry lock timeout; another operation is still active"
        );
        Ok(f)
    }
    /// This install's id, made once in the state: the same for every viewer and stable, unlike a
    /// label (each viewer's own) or a host name (they collide and change). The bridge says it in
    /// its hello and the `list` answer carries it.
    pub fn machine_id(&self) -> Result<String> {
        let path = self.state.join("machine-id");
        let read = || {
            fs::read_to_string(&path)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| Uuid::parse_str(s).is_ok())
        };
        if let Some(id) = read() {
            return Ok(id);
        }
        // Of two processes that start at once, the first file stays and the other reads it.
        atomic::create_once(&path, id().as_bytes(), 0o600).context("machine-id")?;
        read().context("machine-id is not an id; move it away to make a new one")
    }
    /// Remove the temps of writes a crash cut short. The long-running parts (app, web, bridge) call
    /// it as they start.
    pub fn sweep_temps(&self) {
        atomic::sweep(&self.state, 4);
    }
    /// A fresh install id, for a state copied from another computer (both said the same one).
    pub fn new_machine_id(&self) -> Result<()> {
        let path = self.state.join("machine-id");
        atomic::write(&path, id().as_bytes(), 0o600, atomic::Flush::No).context("machine-id")
    }
    pub fn registry(&self) -> Result<Registry> {
        let r: Registry = serde_json::from_slice(&fs::read(self.state.join("registry.json"))?)?;
        ensure!(r.schema_version == 1, "unsupported registry schema");
        Ok(r)
    }
    fn save(&self, r: &Registry) -> Result<()> {
        let target = self.state.join("registry.json");
        let mut saved = r.clone();
        saved.written_by = Some(VERSION.into());
        atomic_json(&target, &saved)
    }
    pub(crate) fn backend(&self) -> backend::Backend {
        backend::Backend::new(self.state.clone(), self.tmux.clone())
    }
    fn command_output(&self, command: &mut Command, input: Option<&[u8]>) -> Result<Output> {
        self.backend().command_output(command, input)
    }
    pub fn tm(&self, args: &[&str]) -> Result<String> {
        self.backend().tm(args)
    }
    fn tm_input(&self, args: &[&str], input: &[u8]) -> Result<String> {
        self.backend().tm_input(args, input)
    }
    fn server(&self) -> Result<String> {
        self.backend().server_marker()
    }
    fn panes(&self) -> Result<Vec<Pane>> {
        match self.tm(&["list-panes", "-a", "-F", PANE_FORMAT]) {
            Ok(output) => parse_panes(&output),
            Err(e)
                if e.to_string().ends_with(": no current target")
                    && self
                        .tm(&["list-sessions", "-F", "#{session_id}"])?
                        .is_empty() =>
            {
                Ok(vec![])
            }
            Err(e) => Err(e),
        }
    }
    /// One fresh tmux client reads the marker and panes in order; no observation is cached.
    fn snapshot_panes(&self, expected_instance: &str) -> Result<Vec<Pane>> {
        let output = match self.tm(&[
            "show-options",
            "-gq",
            "@pctl_instance",
            ";",
            "list-panes",
            "-a",
            "-F",
            PANE_FORMAT,
        ]) {
            Ok(output) => output,
            Err(e)
                if e.to_string().ends_with(": no current target")
                    && self.server()? == expected_instance
                    && self
                        .tm(&["list-sessions", "-F", "#{session_id}"])?
                        .is_empty() =>
            {
                return Ok(vec![]);
            }
            Err(e) => return Err(e),
        };
        parse_snapshot_panes(&output, expected_instance)
    }
    pub fn register_project(&self, name: &str, root: &Path) -> Result<Project> {
        validate_name(name)?;
        let root = fs::canonicalize(root)?;
        ensure!(root.is_dir(), "project root is not a directory");
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        let p = Project {
            main_agent_id: None,
            extra: Default::default(),
            id: id(),
            name: name.into(),
            root: root.to_string_lossy().into(),
        };
        r.projects.push(p.clone());
        self.save(&r)?;
        Ok(p)
    }
    pub fn rename_project(&self, project: &str, name: &str) -> Result<()> {
        validate_name(name)?;
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        r.projects
            .iter_mut()
            .find(|p| p.id == project)
            .context("project not found")?
            .name = name.into();
        self.save(&r)
    }
    pub fn register_agent(
        &self,
        project: &str,
        name: &str,
        cwd: &Path,
        argv: Vec<String>,
        adapter: &str,
    ) -> Result<Agent> {
        self.register_agent_with(project, name, cwd, argv, adapter, false)
    }
    /// `unique`: refused when the name is taken (`session add`), checked under the registry lock.
    pub(crate) fn register_agent_with(
        &self,
        project: &str,
        name: &str,
        cwd: &Path,
        argv: Vec<String>,
        adapter: &str,
        unique: bool,
    ) -> Result<Agent> {
        self.check_session_creation(&argv)?;
        validate_name(name)?;
        validate_argv(&argv)?;
        ensure!(
            adapter == "generic" || adapter == "synthetic",
            "adapter must be generic or synthetic"
        );
        if adapter == "synthetic" {
            ensure_fixture_command(&argv)?;
        }
        let cwd = fs::canonicalize(cwd)?;
        ensure!(cwd.is_dir(), "agent cwd is not a directory");
        ensure!(argv.iter().all(|a| !a.contains('\0')), "argv contains NUL");
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        ensure!(
            r.projects.iter().any(|p| p.id == project),
            "project not found"
        );
        // Checked again under the lock: two adds of one name at once (two arrangers making one exit
        // shell) register one session.
        ensure!(
            !unique || !r.agents.iter().any(|x| x.name == name),
            "conflict: a session named {name} already exists"
        );
        let a = Agent {
            extra: Default::default(),
            id: id(),
            project_id: project.into(),
            name: name.into(),
            cwd: cwd.to_string_lossy().into(),
            argv,
            adapter: adapter.into(),
            input_mode: native_input(),
            conversation: None,
            protected: false,
            worktree: None,
            started_by: None,
            task: None,
            read: vec![],
            registered_at: Some(now()),
        };
        r.agents.push(a.clone());
        self.save(&r)?;
        Ok(a)
    }
    /// A new name for a session, running or not: tmux names its window by the agent ID, and `msg`
    /// finds a session by its name when it sends. `old` binds the queue locks to this mutation.
    pub fn rename_agent(&self, agent: &str, old: &str, name: &str) -> Result<serde_json::Value> {
        validate_name(name)?;
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        ensure!(
            !r.agents.iter().any(|a| a.name == name && a.id != agent),
            "conflict: a session named {name} already exists"
        );
        let a = r
            .agents
            .iter_mut()
            .find(|a| a.id == agent)
            .context("agent not found")?;
        ensure!(
            a.name == old,
            "stale_name: session was renamed while waiting; retry with its current name or ID"
        );
        let changed = a.name != name;
        a.name = name.into();
        let result = serde_json::json!({"agent_id": a.id, "name": a.name, "changed": changed});
        if changed {
            self.save(&r)?;
        }
        Ok(result)
    }
    /// Change a stopped profile without changing its immutable agent identity.
    /// Existing and unresolved runs must be explicitly reconciled first.
    pub fn update_agent(
        &self,
        agent: &str,
        name: &str,
        cwd: &Path,
        argv: Vec<String>,
        adapter: &str,
    ) -> Result<(Agent, bool)> {
        validate_name(name)?;
        validate_argv(&argv)?;
        ensure!(
            adapter == "generic" || adapter == "synthetic",
            "adapter must be generic or synthetic"
        );
        if adapter == "synthetic" {
            ensure_fixture_command(&argv)?;
        }
        let cwd = fs::canonicalize(cwd)?;
        ensure!(cwd.is_dir(), "agent cwd is not a directory");
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        ensure!(
            !r.runs.iter().any(|run| run.agent_id == agent),
            "profile has a current run; explicitly terminate it before editing"
        );
        ensure!(
            !self.state.join(format!("pending-{agent}.json")).exists(),
            "unresolved launch intent; profile changes locked"
        );
        let a = r
            .agents
            .iter_mut()
            .find(|a| a.id == agent)
            .context("agent not found")?;
        let conversation_cleared =
            session::harness(&a.argv) != session::harness(&argv) && a.conversation.is_some();
        if conversation_cleared {
            a.set_conversation(None);
        }
        a.name = name.into();
        a.cwd = cwd.to_string_lossy().into();
        a.argv = argv;
        a.adapter = adapter.into();
        let result = a.clone();
        self.save(&r)?;
        Ok((result, conversation_cleared))
    }
    pub fn configure_input(&self, agent: &str, mode: &str) -> Result<()> {
        ensure!(
            mode == "native" || mode == "terminal-line",
            "input mode must be native or terminal-line"
        );
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        ensure!(
            !r.runs.iter().any(|run| run.agent_id == agent),
            "profile has a current run; explicitly terminate it before changing input mode"
        );
        ensure!(
            !self.state.join(format!("pending-{agent}.json")).exists(),
            "unresolved launch intent; profile changes locked"
        );
        r.agents
            .iter_mut()
            .find(|a| a.id == agent)
            .context("agent not found")?
            .input_mode = mode.into();
        self.save(&r)
    }
    fn project_session(&self, r: &Registry, project: &str) -> Result<Option<String>> {
        let name = format!("p-{}", project.replace('-', ""));
        if let Ok(marker) = self.server() {
            ensure!(
                marker == r.server_instance || marker.is_empty() && r.runs.is_empty(),
                "server identity changed; controls locked"
            );
            if !marker.is_empty() {
                self.retire_old_panel()?;
            }
        } else {
            ensure!(
                r.runs.is_empty(),
                "server disconnected with existing runs; controls locked"
            );
        }
        if let Ok(sessions) = self.tm(&[
            "list-sessions",
            "-F",
            "#{session_name}\t#{session_id}\t#{@pctl_project}",
        ]) {
            for line in sessions.lines() {
                let fields: Vec<_> = line.split('\t').collect();
                if fields.first() == Some(&name.as_str()) {
                    ensure!(
                        fields.len() == 3
                            && valid_native_id(fields[1], '$')
                            && self
                                .tm(&["show-options", "-qv", "-t", fields[1], "@pctl_project"])?
                                .trim()
                                == project,
                        "invalid registered session identity"
                    );
                    return Ok(Some(fields[1].into()));
                }
            }
        }
        Ok(None)
    }
    fn configure_session(&self, r: &Registry, session: &str, project: &str) -> Result<()> {
        let marker = self.server()?;
        if marker.is_empty() {
            self.tm(&["set-option", "-g", "@pctl_instance", &r.server_instance])?;
        } else {
            ensure!(
                marker == r.server_instance,
                "server identity changed; controls locked"
            );
        }
        self.tm(&["set-option", "-s", "exit-empty", "off"])?;
        for (key, value) in [
            ("mouse", "on"),
            ("history-limit", "20000"),
            ("set-clipboard", "external"),
            ("remain-on-exit", "on"),
        ] {
            self.tm(&["set-option", "-g", key, value])?;
        }
        if marker.is_empty() {
            self.apply_theme_chrome()?;
            self.tm(&["bind-key", "-n", "MouseDown3Pane", "send-keys", "-M"])?;
            self.tm(&["bind-key", "-n", "MouseUp3Pane", "send-keys", "-M"])?;
        }
        self.tm(&["set-option", "-t", session, "@pctl_project", project])?;
        if let Some(p) = r.projects.iter().find(|p| p.id == project) {
            self.tm(&[
                "set-option",
                "-t",
                session,
                "@pctl_name",
                &human::literal(&p.name),
            ])?;
        }
        Ok(())
    }
    /// Admission may wait on a different runtime. Reacquire and reject a changed snapshot before
    /// any caller can commit its in-memory registry or orchestration policy.
    fn outside_registry<T>(&self, lock: &File, run: impl FnOnce() -> Result<T>) -> Result<T> {
        let snapshot = || -> Result<Vec<Option<Vec<u8>>>> {
            ["registry.json", "orchestration.json"]
                .iter()
                .map(|name| match fs::read(self.state.join(name)) {
                    Ok(bytes) => Ok(Some(bytes)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(e.into()),
                })
                .collect()
        };
        let before = snapshot()?;
        FileExt::unlock(lock)?;
        let result = run();
        // Always regain the lock, including after a refusal. A caller that catches a start error
        // must still own its lock; it must never save a stale snapshot after a concurrent change.
        lock.lock_exclusive()?;
        if snapshot()? != before {
            return Err(AdmissionChanged.into());
        }
        result
    }
    fn start_locked(
        &self,
        registry_lock: &File,
        r: &mut Registry,
        agent: &str,
        required_build: Option<&build::Build>,
    ) -> Result<Run> {
        let _op = self.op_try(agent)?;
        let a = r
            .agents
            .iter()
            .find(|a| a.id == agent)
            .context("agent not found")?
            .clone();
        let intent = self.state.join(format!("pending-{agent}.json"));
        if intent.exists() {
            self.resolve_launch_intent(r, &intent)?;
        }
        ensure!(
            !r.runs.iter().any(|v| v.agent_id == agent),
            "existing run; use restart with expected-run (including exited runs)"
        );
        let existing = self.project_session(r, &a.project_id)?;
        let session = existing
            .clone()
            .unwrap_or_else(|| format!("p-{}", a.project_id.replace('-', "")));
        let run_id = id();
        private_dir(&self.state.join("launchers"))?;
        private_dir(&self.state.join("events"))?;
        let launcher = self.state.join("launchers").join(format!("{run_id}.sh"));
        let event = self.state.join("events").join(format!("{run_id}.json"));
        let gate = self.state.join("launchers").join(format!("{run_id}.ready"));
        let mut extra = serde_json::Map::new();
        if session::harness(&a.argv) == "kimi" && a.conversation.is_none() {
            extra.insert(
                "kimi_existing_ids".into(),
                serde_json::json!(session::kimi_existing_ids(&a)),
            );
        }
        let argv = session::launch_argv(r, agent)?;
        // The door every start goes through, on both runtimes: the conversation (recorded, or the
        // one the argv resumes) is claimed until this run is saved, and refused when a live Herdr
        // session, another tmux run or any process holds it.
        let conversation = r
            .agents
            .iter()
            .find(|x| x.id == agent)
            .and_then(|x| x.conversation.clone());
        let end = session::harness_args_end(&argv);
        let range = end - session::harness_args(&argv).len()..end;
        let admitted = self.outside_registry(registry_lock, || {
            poh::claim::admit(
                poh::claim::On::Tmux {
                    state: &self.state,
                    agent,
                    name: &a.name,
                    resuming: a.conversation.is_some()
                        || poh::claim::resumed(session::harness(&a.argv), &a.argv).is_some(),
                },
                session::harness(&argv),
                argv,
                range,
                conversation.as_deref(),
                &mut Default::default(),
            )
        })?;
        // Only the executable may change from here (the resolved build); the selectors stay.
        let mut argv = admitted.argv().to_vec();
        let running_build = self.resolve_build(&a).map(|(index, build)| {
            if required_build.is_some() {
                argv[index] = build.resolved_path.to_string_lossy().into_owned();
            }
            build
        });
        if let Some(required) = required_build {
            ensure!(
                running_build.as_ref() == Some(required),
                "installed build changed; session left stopped"
            );
        }
        let pctl_bin = std::env::current_exe()?.to_string_lossy().into_owned();
        if session::harness(&a.argv) == "codex" {
            // CLI overrides select the embedded server; a shared daemon has another pane's env.
            let mut overrides = Vec::new();
            for (key, value) in [
                ("PCTL_AGENT_ID", a.id.clone()),
                ("PCTL_RUN_ID", run_id.clone()),
                ("PCTL_STATE", self.state.to_string_lossy().into_owned()),
                ("PCTL_PROJECT_ID", a.project_id.clone()),
                ("PCTL_TMUX", self.tmux.to_string_lossy().into_owned()),
                ("PCTL_BIN", pctl_bin.clone()),
            ] {
                overrides.extend([
                    "-c".to_string(),
                    format!(
                        "shell_environment_policy.set.{key}={}",
                        serde_json::to_string(&value)?
                    ),
                ]);
            }
            if let Some(root) = worktree::codex_trust_root(r, &a)? {
                // An inline table quotes path keys correctly even when a path contains dots.
                overrides.extend([
                    "-c".to_string(),
                    format!(
                        "projects={{{}={{trust_level=\"trusted\"}}}}",
                        serde_json::to_string(&root.to_string_lossy())?
                    ),
                ]);
            }
            let at = session::harness_args_end(&argv);
            argv.splice(at..at, overrides);
        }
        let script = format!(
            "#!/bin/sh\nunset PCTL_TELL_RECEIPT PCTL_TELL_SENDER_HOST PCTL_STARTING_SERVER\nwhile [ ! -f {} ]; do sleep 0.05; done\ncd -- {} || exit 126\nexport PCTL_RUN_ID={}\nexport PCTL_EVENT_FILE={}\nexport PCTL_BIN={}\nexport PCTL_STATE={}\nexport PCTL_TMUX={}\nexport PCTL_PROJECT_ID={}\nexport PCTL_AGENT_ID={}\nexec {}\n",
            shell_quote(&gate.to_string_lossy()),
            shell_quote(&a.cwd),
            shell_quote(&run_id),
            shell_quote(&event.to_string_lossy()),
            shell_quote(&pctl_bin),
            shell_quote(&self.state.to_string_lossy()),
            shell_quote(&self.tmux.to_string_lossy()),
            shell_quote(&a.project_id),
            shell_quote(&a.id),
            argv.iter()
                .map(|s| shell_quote(s))
                .collect::<Vec<_>>()
                .join(" ")
        );
        private_write(&launcher, script.as_bytes())?;
        let launch = format!("exec /bin/sh {}", shell_quote(&launcher.to_string_lossy()));
        atomic_json(
            &intent,
            &serde_json::json!({"agent_id":agent,"run_id":run_id,"session":session,"created_at":now(),"state":"pending_native_pane"}),
        )?;
        let format = "#{session_id}\t#{pane_id}\t#{window_id}\t#{pane_pid}";
        let window = format!("a-{}", &a.id[..8]);
        let raw = if existing.is_some() {
            self.tm(&[
                "new-window",
                "-d",
                "-t",
                &session,
                "-n",
                &window,
                "-P",
                "-F",
                format,
                &launch,
            ])?
        } else {
            // Configure history before the first pane exists, and keep the empty server after its last run.
            self.tm(&[
                "start-server",
                ";",
                "set-option",
                "-s",
                "exit-empty",
                "off",
                ";",
                "set-option",
                "-g",
                "history-limit",
                "20000",
                ";",
                "new-session",
                "-d",
                "-s",
                &session,
                "-n",
                &window,
                "-x",
                "120",
                "-y",
                "36",
                "-P",
                "-F",
                format,
                &launch,
            ])?
        };
        let parts: Vec<_> = raw.split('\t').collect();
        ensure!(
            parts.len() == 4,
            "unexpected launch result; inspect isolated server before retrying"
        );
        ensure!(
            valid_native_id(parts[0], '$')
                && valid_native_id(parts[1], '%')
                && valid_native_id(parts[2], '@')
                && !parts[3].is_empty()
                && parts[3].chars().all(|c| c.is_ascii_digit()),
            "invalid pane/window/process identity; launch remains gated"
        );
        let session = parts[0].to_string();
        if existing.is_none() {
            self.configure_session(r, &session, &a.project_id)?;
        }
        let run = Run {
            extra,
            id: run_id,
            agent_id: a.id,
            project_id: a.project_id,
            server_instance: r.server_instance.clone(),
            session,
            pane: parts[1].into(),
            window: parts[2].into(),
            pid: parts[3].into(),
            process_start: process_start(parts[3]).context(
                "cannot identify new pane process; launch remains gated; inspect before retrying",
            )?,
            started_at: now(),
            running_build,
            context_at_start: None,
            context_now: None,
        };
        // Commit the generation before enabling the real command. Any subsequent failure leaves
        // a blocked launcher and registered run; Start cannot accidentally duplicate the command.
        note_run_end(r, agent);
        r.runs.retain(|x| x.agent_id != agent);
        r.runs.push(run.clone());
        self.save(r)?;
        for (key, value) in [
            ("@pctl_run", &run.id),
            ("@pctl_agent", &run.agent_id),
            ("@pctl_project", &run.project_id),
        ] {
            self.tm(&["set-option", "-p", "-t", &run.pane, key, value])?;
        }
        // A shell is watched for the program in its foreground (the control connection subscribes
        // to the pane command of panes that carry this option, and of no other).
        if session::is_shell(&a.argv) {
            self.tm(&["set-option", "-p", "-t", &run.pane, "@pctl_shell", "1"])?;
        }
        // Display only: the tab shows the agent's name; the window name stays an ID.
        self.tm(&[
            "set-option",
            "-w",
            "-t",
            &run.window,
            "@pctl_tab",
            &human::literal(&a.name),
        ])?;
        self.tm(&[
            "set-option",
            "-w",
            "-t",
            &run.window,
            "synchronize-panes",
            "off",
        ])?;
        self.refresh_event_locked(r, &run.agent_id, &run.id, "launch")?;
        self.audit("start", &run.id, "registered; releasing launch gate")?;
        private_write(&gate, b"ready\n")?;
        fs::remove_file(intent)?;
        session::lifecycle_expected(self, r, &run.agent_id)?;
        if let Some(notice) = admitted.herdr_notice() {
            eprintln!("pctl: {notice}");
        }
        Ok(run)
    }
    /// A start that ended before its gate was released (the process stopped, tmux failed) left its
    /// intent: its pane, if any, still waits on the gate and never ran the command, so it is closed
    /// and the intent dropped. A released gate, or a run registered and still gated, is left to a
    /// person (the latter's restart clears it).
    fn resolve_launch_intent(&self, r: &Registry, intent: &Path) -> Result<()> {
        let refuse = || {
            anyhow::anyhow!(
                "unresolved launch intent; inspect isolated server and registry before retrying"
            )
        };
        let v: serde_json::Value =
            serde_json::from_slice(&fs::read(intent)?).map_err(|_| refuse())?;
        let run = v["run_id"]
            .as_str()
            .filter(|id| uuid::Uuid::parse_str(id).is_ok())
            .ok_or_else(refuse)?;
        let gate = self.state.join("launchers").join(format!("{run}.ready"));
        ensure!(
            !gate.exists() && !r.runs.iter().any(|x| x.id == run),
            "unresolved launch intent; inspect isolated server and registry before retrying"
        );
        let launcher = self.state.join("launchers").join(format!("{run}.sh"));
        let launcher = launcher.to_string_lossy();
        let panes = self.tm(&[
            "list-panes",
            "-a",
            "-F",
            "#{pane_id}\t#{pane_start_command}",
        ]);
        // No server means no pane; a pane missed here still waits on a gate nothing will write.
        for line in panes.as_deref().unwrap_or_default().lines() {
            if let Some((pane, command)) = line.split_once('\t')
                && command.contains(launcher.as_ref())
            {
                self.tm(&["kill-pane", "-t", pane])?;
            }
        }
        let _ = fs::remove_file(launcher.as_ref());
        fs::remove_file(intent)?;
        self.audit("start", run, "gated launch intent resolved")
    }
    pub fn start(&self, agent: &str) -> Result<Run> {
        self.prepare_server()?;
        let _op = self.op_lock(agent)?;
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        let profile = r
            .agents
            .iter()
            .find(|a| a.id == agent)
            .context("agent not found")?;
        session::check_expected(self, &r, profile)?;
        self.start_locked(&_lock, &mut r, agent, None)
    }
    fn guard(&self, r: &Registry, agent: &str, expected: &str, alive: bool) -> Result<Pane> {
        let run = r
            .runs
            .iter()
            .find(|x| x.agent_id == agent)
            .context("no current run")?;
        let profile = r
            .agents
            .iter()
            .find(|a| a.id == agent)
            .context("session missing")?;
        session::check_expected(self, r, profile)?;
        ensure!(
            run.id == expected,
            "stale_run: expected-run does not match current run"
        );
        let panes = self.snapshot_panes(&run.server_instance)?;
        self.guard_panes(run, &panes, alive)
    }
    /// Validate a fresh, server-checked pane observation; callers never cache it for a mutation.
    fn guard_panes(&self, run: &Run, panes: &[Pane], alive: bool) -> Result<Pane> {
        let p = panes
            .iter()
            .find(|p| p.pane == run.pane)
            .context("pane missing; controls locked")?
            .clone();
        check_identity(run, &p)?;
        ensure!(
            panes.iter().filter(|p| p.pane == run.pane).count() == 1,
            "linked window is unsupported; controls locked"
        );
        if !p.dead {
            ensure!(
                !run.process_start.is_empty()
                    && process_start(&p.pid)
                        .context("live process identity unavailable; controls locked")?
                        == run.process_start,
                "process identity changed (external respawn); controls locked"
            );
        }
        if alive {
            ensure!(!p.dead, "pane process exited");
        }
        Ok(p)
    }
    pub fn snapshot(&self) -> Result<Snapshot> {
        let r = self.registry()?;
        let observation = self.snapshot_panes(&r.server_instance);
        let connected = observation.is_ok();
        let error = observation.as_ref().err().map(|e| e.to_string());
        let agents = r
            .agents
            .iter()
            .map(|a| {
                let mut run = r.runs.iter().find(|v| v.agent_id == a.id).cloned();
                let mut guard_error = None;
                let process = if let Some(run) = &mut run {
                    match &observation {
                        Err(_) => "unknown".into(),
                        Ok(panes) => match panes.iter().find(|p| p.pane == run.pane) {
                            None => "missing".into(),
                            Some(p) => {
                                run.window = p.window.clone();
                                if panes.iter().filter(|v| v.pane == run.pane).count() != 1 {
                                    guard_error = Some(
                                        "linked window is unsupported; controls locked".into(),
                                    );
                                    "unknown".into()
                                } else if let Err(e) = check_identity(run, p) {
                                    guard_error = Some(e.to_string());
                                    "unknown".into()
                                } else if !p.dead
                                    && (run.process_start.is_empty()
                                        || process_start(&p.pid).ok().as_deref()
                                            != Some(run.process_start.as_str()))
                                {
                                    guard_error =
                                        Some("process identity changed (external respawn)".into());
                                    "unknown".into()
                                } else if p.dead {
                                    format!("exited({})", p.exit)
                                } else if !self
                                    .state
                                    .join("launchers")
                                    .join(format!("{}.ready", run.id))
                                    .exists()
                                {
                                    "starting".into()
                                } else {
                                    "running".into()
                                }
                            }
                        },
                    }
                } else {
                    "not_started".into()
                };
                let mut task = "unknown".to_string();
                let mut evidence = if connected {
                    "observed:tmux"
                } else {
                    "unknown"
                }
                .to_string();
                if a.adapter == "synthetic"
                    && guard_error.is_none()
                    && connected
                    && process == "running"
                    && let Some(run) = &run
                {
                    if let Ok(event) =
                        read_event(&self.state.join("events").join(format!("{}.json", run.id)))
                    {
                        if event.run_id == run.id
                            && event.observed_at <= now()
                            && now().saturating_sub(event.observed_at) <= 10
                            && [
                                "working",
                                "waiting_input",
                                "waiting_approval",
                                "completed",
                                "unknown",
                            ]
                            .contains(&event.state.as_str())
                        {
                            task = event.state;
                            evidence = "observed:synthetic_fixture".into();
                        } else {
                            evidence =
                                "tmux current; synthetic task evidence stale or invalid".into();
                        }
                    } else {
                        evidence = "tmux current; no valid synthetic task event".into();
                    }
                }
                let mut report = run
                    .as_ref()
                    .and_then(|run| self.load_report(a, run).ok().flatten());
                if let Some(report) = &mut report {
                    report.fresh &= process == "running" && guard_error.is_none();
                }
                AgentView {
                    pending_messages: 0,
                    report,
                    agent: a.clone(),
                    run,
                    process,
                    task,
                    evidence,
                    observed_at: now(),
                    guard_error,
                }
            })
            .collect();
        Ok(Snapshot {
            projects: r.projects,
            agents,
            connected,
            error,
        })
    }
    pub fn focus(&self, agent: &str, expected: &str) -> Result<()> {
        let _lock = self.lock()?;
        let r = self.registry()?;
        self.focus_locked(&r, agent, expected)
    }
    fn focus_locked(&self, r: &Registry, agent: &str, expected: &str) -> Result<()> {
        let p = self.guard(r, agent, expected, false)?;
        let clients = self.clients()?;
        ensure!(
            clients.len() <= 1,
            "focus supports one interactive client in this pilot"
        );
        self.tm(&["select-window", "-t", &p.window])?;
        self.tm(&["select-pane", "-t", &p.pane])?;
        if let Some(client) = clients.first() {
            let name = client
                .split('|')
                .next()
                .context("invalid client identity")?;
            self.tm(&["switch-client", "-c", name, "-t", &p.session])?;
        }
        Ok(())
    }
    pub fn zoom(&self, agent: &str, expected: &str) -> Result<()> {
        let _lock = self.lock()?;
        let r = self.registry()?;
        self.zoom_locked(&r, agent, expected)
    }
    fn zoom_locked(&self, r: &Registry, agent: &str, expected: &str) -> Result<()> {
        let p = self.guard(r, agent, expected, false)?;
        self.tm(&["resize-pane", "-Z", "-t", &p.pane])?;
        Ok(())
    }
    pub fn pair(&self, agent: &str, expected: &str, other: &str, other_run: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        self.pair_locked(&mut r, agent, expected, other, other_run)
    }
    fn pair_locked(
        &self,
        r: &mut Registry,
        agent: &str,
        expected: &str,
        other: &str,
        other_run: &str,
    ) -> Result<()> {
        let p = self.guard(r, agent, expected, false)?;
        let q = self.guard(r, other, other_run, false)?;
        ensure!(p.pane != q.pane, "cannot pair a pane with itself");
        ensure!(
            !p.synchronized && !q.synchronized,
            "synchronize-panes must be off before layout changes"
        );
        if p.window != q.window {
            self.tm(&["join-pane", "-d", "-h", "-s", &q.pane, "-t", &p.pane])?;
            // Only this checked move changes the saved location; external moves still fail closed.
            let moved = r
                .runs
                .iter_mut()
                .find(|run| run.id == other_run)
                .context("run disappeared during pairing")?;
            moved.session = p.session.clone();
            moved.window = p.window.clone();
            self.save(r).context("outcome_unknown: panes joined but location persistence failed; inspect before retrying")?;
        }
        self.tm(&[
            "set-option",
            "-w",
            "-t",
            &p.window,
            "synchronize-panes",
            "off",
        ])?;
        Ok(())
    }
    pub fn split(&self, agent: &str, expected: &str) -> Result<()> {
        let _lock = self.lock()?;
        let r = self.registry()?;
        self.split_locked(&r, agent, expected)
    }
    fn split_locked(&self, r: &Registry, agent: &str, expected: &str) -> Result<()> {
        let p = self.guard(r, agent, expected, false)?;
        ensure!(
            !p.synchronized,
            "synchronize-panes must be off before layout changes"
        );
        let count = self
            .panes()?
            .iter()
            .filter(|v| v.window == p.window && !self.legacy_sidebar(r, v))
            .count();
        if count > 1 {
            self.tm(&[
                "break-pane",
                "-d",
                "-s",
                &p.pane,
                "-t",
                &format!("{}:", p.session),
            ])?;
        }
        Ok(())
    }
    pub fn terminate(&self, agent: &str, expected: &str) -> Result<()> {
        let _op = self.op_lock(agent)?;
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        self.terminate_locked(&mut r, agent, expected)
    }
    fn terminate_locked(&self, r: &mut Registry, agent: &str, expected: &str) -> Result<()> {
        let _op = self.op_try(agent)?;
        let p = self.guard(r, agent, expected, false)?;
        self.refresh_event_locked(r, agent, expected, "lifecycle")?;
        self.retire_old_panel()?;
        self.tm(&["kill-pane", "-t", &p.pane])?;
        ensure!(
            !self.panes()?.iter().any(|v| v.pane == p.pane),
            "termination outcome_unknown"
        );
        note_run_end(r, agent);
        r.runs.retain(|x| x.agent_id != agent);
        self.save(r)?;
        self.audit(
            "terminate",
            expected,
            "pane_removed; external descendants not guaranteed",
        )?;
        session::lifecycle_expected(self, r, agent)
    }
    fn check_restart_work(pane: &Pane, force: bool) -> Result<()> {
        if !pane.dead && !force {
            let work = foreground::work_blockers(&pane.pid);
            ensure!(
                work.is_empty(),
                "restart_refused: {}; only session restart --force overrides pane work",
                work.join("; ")
            );
        }
        Ok(())
    }
    /// A restart in a fresh conversation: the saved one is forgotten only once the run to restart
    /// has been checked, under the lock that restarts it, so a refusal (`stale_run`) changes nothing.
    pub(crate) fn restart_fresh(&self, agent: &str, expected: &str, force: bool) -> Result<Run> {
        let _op = self.op_lock(agent)?;
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        self.guard(&r, agent, expected, false)?;
        self.restart_locked(&_lock, &mut r, agent, expected, None, force, true)
    }
    pub fn restart(&self, agent: &str, expected: &str, force: bool) -> Result<Run> {
        let _op = self.op_lock(agent)?;
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        self.restart_locked(&_lock, &mut r, agent, expected, None, force, false)
    }
    #[allow(clippy::too_many_arguments)]
    fn restart_locked(
        &self,
        registry_lock: &File,
        r: &mut Registry,
        agent: &str,
        expected: &str,
        required_build: Option<&build::Build>,
        force: bool,
        new_conversation: bool,
    ) -> Result<Run> {
        let _op = self.op_try(agent)?;
        let p = self.guard(r, agent, expected, false)?;
        Self::check_restart_work(&p, force)?;
        self.refresh_event_locked(r, agent, expected, "lifecycle")?;
        let old = r
            .runs
            .iter()
            .find(|r| r.agent_id == agent)
            .context("no current run")?
            .clone();
        self.retire_old_panel()?;
        if let Some(required) = required_build {
            self.check_refresh_locked(r, agent, expected, required)?;
        }
        // shortcut: work can start after this last snapshot; eliminating that window needs process freezing.
        Self::check_restart_work(&p, force)?;
        self.tm(&["kill-pane", "-t", &p.pane])?;
        ensure!(
            !self.panes()?.iter().any(|v| v.pane == p.pane),
            "restart outcome_unknown; no new run created"
        );
        // Claude Code takes ~1.7 s to exit after SIGHUP; 0.5 s left every real Claude restart lost.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !process_ended(&old)? {
            ensure!(
                Instant::now() < deadline,
                "old_process_survived: no new run created"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        note_run_end(r, agent);
        r.runs.retain(|x| x.agent_id != agent);
        if new_conversation && let Some(a) = r.agents.iter_mut().find(|a| a.id == agent) {
            a.set_conversation(None);
        }
        self.save(r)?;
        self.audit("restart", expected, "old_pane_removed")?;
        self.start_locked(registry_lock, r, agent, required_build)
    }
    pub fn save_draft(&self, agent: &str, expected: &str, text: &str) -> Result<()> {
        let _lock = self.lock()?;
        let r = self.registry()?;
        self.save_draft_locked(&r, agent, expected, text)
    }
    fn save_draft_locked(
        &self,
        r: &Registry,
        agent: &str,
        expected: &str,
        text: &str,
    ) -> Result<()> {
        let run = r
            .runs
            .iter()
            .find(|r| r.agent_id == agent)
            .context("no current run")?;
        ensure!(
            run.id == expected,
            "stale_run: draft binding no longer matches"
        );
        ensure!(text.len() <= 1024 * 1024, "draft exceeds 1 MiB");
        private_dir(&self.state.join("drafts"))?;
        atomic_json(
            &self.state.join("drafts").join(format!("{}.json", run.id)),
            &serde_json::json!({"agent_id":agent,"run_id":expected,"text":text,"saved_at":now(),"sent":false}),
        )
    }
    pub fn load_draft(&self, agent: &str, expected: &str) -> Result<Option<String>> {
        let _lock = self.lock()?;
        let r = self.registry()?;
        let run = r
            .runs
            .iter()
            .find(|r| r.agent_id == agent)
            .context("no current run")?;
        ensure!(
            run.id == expected,
            "stale_run: draft binding no longer matches"
        );
        let path = self.state.join("drafts").join(format!("{expected}.json"));
        let raw = match fs::read(path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let draft: serde_json::Value = serde_json::from_slice(&raw)?;
        ensure!(
            draft["agent_id"] == agent && draft["run_id"] == expected,
            "draft identity mismatch"
        );
        Ok(Some(
            draft["text"].as_str().context("invalid draft text")?.into(),
        ))
    }
    /// Deliver the literal Ctrl-C key only. A raw-mode harness may interpret it
    /// differently; this does not assert SIGINT or task cancellation.
    pub fn send_ctrl_c(&self, agent: &str, expected: &str) -> Result<()> {
        let _lock = self.lock()?;
        let r = self.registry()?;
        self.send_ctrl_c_locked(&r, agent, expected)
    }
    fn send_ctrl_c_locked(&self, r: &Registry, agent: &str, expected: &str) -> Result<()> {
        let pane = self.guard(r, agent, expected, true)?;
        ensure!(!pane.in_mode, "pane is in copy/other mode");
        ensure!(
            !pane.synchronized,
            "synchronize-panes is enabled; input rejected"
        );
        self.refresh_event_locked(r, agent, expected, "input")?;
        match self.tm(&["send-keys", "-t", &pane.pane, "C-c"]) {
            Ok(_) => self
                .audit(
                    "ctrl_c_key",
                    expected,
                    "key_delivered; interruption unverified",
                )
                .context("key_delivered but audit failed; do not retry"),
            Err(error) => bail!("outcome_unknown; do not retry automatically: {error}"),
        }
    }
    /// Explicit, opt-in PTY input. Paste is transmission and may be interpreted
    /// immediately by a harness; it is never represented as a safe local draft.
    pub fn paste_line(&self, agent: &str, expected: &str, text: &str) -> Result<()> {
        ensure!(
            !text.is_empty() && !text.chars().any(char::is_control),
            "terminal paste accepts one nonempty printable line only"
        );
        ensure!(text.len() <= 4096, "terminal input exceeds 4096 bytes");
        let _lock = self.lock()?;
        let r = self.registry()?;
        ensure_terminal_input(&r, agent)?;
        self.deliver_text(&r, agent, expected, text.as_bytes(), "terminal_paste", None)
    }
    pub fn submit_line(&self, agent: &str, expected: &str) -> Result<()> {
        self.submit_line_held(agent, expected, None, None)
    }
    /// `hold`: the id of the pane's input hold the Enter belongs to (`session::InputHeld`).
    pub(crate) fn submit_line_held(
        &self,
        agent: &str,
        expected: &str,
        hold: Option<&str>,
        observed: Option<(&PreparedEnter, &session::InputRevision)>,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let r = self.registry()?;
        self.submit_line_locked(&r, agent, expected, hold, observed)
    }
    pub(crate) fn submit_line_locked(
        &self,
        r: &Registry,
        agent: &str,
        expected: &str,
        hold: Option<&str>,
        observed: Option<(&PreparedEnter, &session::InputRevision)>,
    ) -> Result<()> {
        ensure_terminal_input(r, agent)?;
        let prepared;
        let (target, revision) = if let Some((target, revision)) = observed {
            ensure!(
                target.agent == agent && target.run == expected && target.hold.as_deref() == hold,
                "not_sent: prepared Enter target changed"
            );
            ensure!(
                r.runs.iter().any(|run| run.agent_id == agent
                    && run.id == expected
                    && run.pane == target.pane),
                "not_sent: prepared Enter run changed"
            );
            (target, Some(revision))
        } else {
            prepared = self.prepare_enter(r, agent, expected, hold, None)?;
            (&prepared, None)
        };
        let pane = &target.pane;
        match self.write_in_front(
            r,
            agent,
            pane,
            hold,
            Some((target, revision)),
            &["send-keys", "-t", pane, "Enter"],
        ) {
            Err(e)
                if ["no_agent", "not_sent", "busy"]
                    .iter()
                    .any(|w| e.to_string().starts_with(w)) =>
            {
                Err(e)
            }
            Ok(_) => self
                .audit(
                    "terminal_enter",
                    expected,
                    "key_delivered; acceptance unverified",
                )
                .context("outcome_unknown: key_delivered but audit failed; do not retry"),
            Err(error) => bail!("outcome_unknown; do not retry automatically: {error}"),
        }
    }
    /// Persist Enter intent and validate the target before reading the final composer. No disk
    /// mutation or target RPC belongs between that capture and its guarded write.
    pub(crate) fn prepare_enter(
        &self,
        r: &Registry,
        agent: &str,
        expected: &str,
        hold: Option<&str>,
        control: Option<control::InputConnection>,
    ) -> Result<PreparedEnter> {
        ensure_terminal_input(r, agent)?;
        let pane = self.guard(r, agent, expected, true)?;
        if hold.is_some() {
            ensure!(
                !pane.in_mode && !pane.synchronized,
                "not_sent: composer input mode changed; nothing sent"
            );
            ensure!(
                !self.session_signals(r).blocks_auto_send(expected),
                "not_sent: native permission blocks automatic Enter; nothing sent"
            );
        } else {
            ensure!(!pane.in_mode, "pane is in copy/other mode");
            ensure!(
                !pane.synchronized,
                "synchronize-panes is enabled; input rejected"
            );
        }
        let front = self.input_front(r, agent, &pane.pane)?;
        self.refresh_event_locked(r, agent, expected, "input")?;
        if hold.is_some() {
            let a = r
                .agents
                .iter()
                .find(|a| a.id == agent)
                .context("Enter recipient gone")?;
            crate::tellq::own_enter_revision(
                &self.state,
                &a.name,
                expected,
                self.paste_epoch(agent, expected)?,
            )?;
        }
        Ok(PreparedEnter {
            pane: pane.pane,
            agent: agent.into(),
            run: expected.into(),
            hold: hold.map(str::to_owned),
            front,
            control,
        })
    }
    fn deliver_text(
        &self,
        r: &Registry,
        agent: &str,
        expected: &str,
        text: &[u8],
        action: &str,
        paste_id: Option<&str>,
    ) -> Result<()> {
        let p = self.guard(r, agent, expected, true)?;
        ensure!(!p.in_mode, "pane is in copy/other mode");
        ensure!(
            !p.synchronized,
            "synchronize-panes is enabled; input rejected"
        );
        let name = paste_id
            .map(str::to_owned)
            .unwrap_or_else(|| format!("pctl-{}", id()));
        if let Err(error) = self.tm_input(&["load-buffer", "-b", &name, "-"], text) {
            let _ = self.tm(&["delete-buffer", "-b", &name]);
            return Err(error);
        }
        let latest = match self.guard(r, agent, expected, true) {
            Ok(p) if !p.in_mode && !p.synchronized => p,
            _ => {
                let _ = self.tm(&["delete-buffer", "-b", &name]);
                bail!("target changed while staging; nothing sent")
            }
        };
        let mut paste = vec!["paste-buffer", "-d", "-b", &name, "-t", &latest.pane];
        if paste_id.is_some() {
            paste.push("-p");
        }
        self.refresh_event_locked(r, agent, expected, "input")?;
        match self.write_in_front(r, agent, &latest.pane, None, None, &paste) {
            Ok(_) => {
                if let Some(paste) = paste_id {
                    let a = r
                        .agents
                        .iter()
                        .find(|a| a.id == agent)
                        .context("paste recipient gone")?;
                    let composer = if self.live_harness(a) == "hermes" {
                        self.pasted_hermes_composer(r, a, expected)?
                    } else {
                        None
                    };
                    crate::tellq::acknowledge_paste(
                        &self.state,
                        &a.name,
                        expected,
                        paste,
                        self.paste_epoch(agent, expected)?,
                        composer.as_deref(),
                    )?;
                }
                self.audit(action, expected, "input_delivered; acceptance unverified")
                    .context("input_delivered but audit failed; do not retry")
            }
            Err(e)
                if e.to_string().starts_with("no_agent") || e.to_string().starts_with("busy") =>
            {
                let _ = self.tm(&["delete-buffer", "-b", &name]);
                Err(e)
            }
            Err(error) => {
                let _ = self.tm(&["delete-buffer", "-b", &name]);
                bail!("outcome_unknown; do not retry automatically: {error}")
            }
        }
    }
    /// `write` (one tmux command into `pane`) runs only while the program in front of a shell
    /// session's terminal is still the agent seen now, in the same server step. An agent that quits
    /// after the last check leaves the shell as it is: no text typed into it, no Enter pressed.
    /// With `hold` (an input hold's id, `session::InputHeld`) it runs only while that hold is still
    /// the pane's and input still off, and it lets the hold go in the same step: keys typed since
    /// pctl's last look were dropped, never sent with it. A hold let go before (its timer) sends
    /// nothing: not_sent.
    fn write_in_front(
        &self,
        r: &Registry,
        agent: &str,
        pane: &str,
        hold: Option<&str>,
        observed: Option<PreparedWrite<'_>>,
        write: &[&str],
    ) -> Result<String> {
        let a = r
            .agents
            .iter()
            .find(|a| a.id == agent)
            .context("agent not found")?;
        let quoted = write
            .iter()
            .map(|w| shell_quote(w))
            .collect::<Vec<_>>()
            .join(" ");
        let run = r
            .runs
            .iter()
            .find(|run| run.agent_id == agent)
            .context("no current run")?;
        let identity = format!(
            "#{{&&:#{{==:#{{@pctl_run}},{}}},#{{&&:#{{==:#{{@pctl_agent}},{agent}}},#{{&&:#{{==:#{{pane_pid}},{}}},#{{==:#{{pane_dead}},0}}}}}}}}",
            run.id, run.pid
        );
        // The gate: with a hold, that hold still the pane's and input still off (the write lets it
        // go); without one, input on, since tmux drops what is written to a pane another sender holds.
        let (gate, release, shut) = match hold {
            Some(id) => (
                format!("#{{&&:#{{pane_input_off}},#{{==:#{{@pctl_hold}},{id}}}}}"),
                format!("select-pane -e -t {pane} ; set-option -p -t {pane} -u @pctl_hold ; "),
                "pctl-input-on",
            ),
            None => (
                "#{==:#{pane_input_off},0}".to_string(),
                String::new(),
                "pctl-busy",
            ),
        };
        let gate = format!("#{{&&:{gate},{identity}}}");
        // The write when the gate and `condition` hold; a closed gate says so first.
        let conditional = |condition: &str, failed: &str| -> Result<String> {
            let both = if condition.is_empty() {
                gate.clone()
            } else {
                format!("#{{&&:{condition},{gate}}}")
            };
            let then = if let Some((_, Some(revision))) = observed {
                let checked = revision.condition();
                let final_check =
                    format!("#{{&&:{checked},#{{&&:#{{==:#{{pane_input_off}},0}},{identity}}}}}");
                let final_check = if condition.is_empty() {
                    final_check
                } else {
                    format!("#{{&&:{final_check},{condition}}}")
                };
                // Hooks on release may yield; recheck immediately before the only write.
                let write = format!(
                    "{release}if-shell -F -t {pane} {} {} 'display-message -p pctl-composer-changed'",
                    shell_quote(&final_check),
                    shell_quote(&quoted)
                );
                format!(
                    "if-shell -F -t {pane} {} {} 'display-message -p pctl-composer-changed'",
                    shell_quote(&checked),
                    shell_quote(&write)
                )
            } else {
                format!("{release}{quoted}")
            };
            let says = format!("display-message -p {failed}");
            let closed = format!("display-message -p {shut}");
            let args = [
                "if-shell",
                "-F",
                "-t",
                pane,
                &gate,
                "display-message -p pctl-gate",
                &closed,
                ";",
                "if-shell",
                "-F",
                "-t",
                pane,
                &both,
                &then,
                &says,
            ];
            let out = match observed.and_then(|(target, _)| target.control.as_ref()) {
                Some(control) => control.tm(&args),
                None => self.tm(&args),
            }?;
            ensure!(
                !out.contains("pctl-input-on"),
                "not_sent: {}'s input came back before pctl's Enter; nothing sent",
                a.name
            );
            ensure!(
                !out.contains("pctl-busy"),
                "busy: pctl is typing a message into {}; nothing sent; try again",
                a.name
            );
            ensure!(
                !out.contains("pctl-composer-changed"),
                "not_sent: composer changed before input; nothing sent"
            );
            Ok(out)
        };
        let fresh_front;
        let front = if let Some((prepared, _)) = observed {
            &prepared.front
        } else {
            fresh_front = self.input_front(r, agent, pane)?;
            &fresh_front
        };
        let out = conditional(
            front,
            if front.is_empty() {
                shut
            } else {
                "pctl-front-changed"
            },
        )?;
        ensure!(
            !out.contains("pctl-front-changed"),
            "no_agent: {}'s foreground program changed; nothing sent",
            a.name
        );
        Ok(out)
    }
    fn input_front(&self, r: &Registry, agent: &str, pane: &str) -> Result<String> {
        let a = r
            .agents
            .iter()
            .find(|a| a.id == agent)
            .context("agent not found")?;
        let run = r
            .runs
            .iter()
            .find(|x| x.agent_id == agent)
            .context("no current run")?;
        let no_agent = || anyhow::anyhow!("no_agent: {} runs a shell; no agent to tell", a.name);
        // The name is the agent's only if one agent, the same process, was in front before and
        // after it was read; never the shell's.
        let shell = session::is_shell(&a.argv);
        let before = if shell {
            Some(foreground::of_pane_now(&run.pid).ok_or_else(no_agent)?)
        } else {
            ensure!(
                foreground::pane_in_foreground(&run.pid),
                "no_agent: {} no longer owns terminal input; nothing sent",
                a.name
            );
            None
        };
        let front = self.tm(&[
            "display-message",
            "-p",
            "-t",
            pane,
            "#{pane_current_command}",
        ])?;
        ensure!(
            if shell {
                foreground::of_pane_now(&run.pid) == before
            } else {
                foreground::pane_in_foreground(&run.pid)
            },
            "no_agent: {} runs a shell; no agent to tell",
            a.name
        );
        // An agent under a wrapper that does not exec it (`bash -c …`) is named like the shell,
        // and the shell alone would pass the check below: tmux cannot tell them apart.
        ensure!(
            !shell || Some(front.trim_start_matches('-')) != session::shell_name(&a.argv),
            "no_agent: the program in front of {} cannot be told from its shell; nothing typed",
            a.name
        );
        let front = front
            .replace('#', "##")
            .replace(',', "#,")
            .replace('}', "#}");
        Ok(format!("#{{==:#{{pane_current_command}},{front}}}"))
    }
    pub fn send_synthetic(&self, agent: &str, expected: &str, text: &str) -> Result<()> {
        ensure!(
            !text.chars().any(|c| c.is_control()),
            "synthetic send accepts one printable line only"
        );
        ensure!(text.len() <= 4096, "synthetic input exceeds 4096 bytes");
        let _lock = self.lock()?;
        let r = self.registry()?;
        let a = r
            .agents
            .iter()
            .find(|a| a.id == agent)
            .context("agent not found")?;
        ensure!(
            a.adapter == "synthetic",
            "unsupported: generic agents require direct native input"
        );
        ensure_fixture_command(&a.argv)?;
        self.deliver_text(
            &r,
            agent,
            expected,
            format!("{text}\n").as_bytes(),
            "synthetic_input",
            None,
        )
    }
    pub fn clients(&self) -> Result<Vec<String>> {
        Ok(self
            .tm(&[
                "list-clients",
                "-f",
                bridge::NOT_CONTROL,
                "-F",
                "#{client_name}|#{client_pid}|#{client_created}",
            ])?
            .lines()
            .map(str::to_string)
            .collect())
    }
    pub fn detach(&self, client: &str) -> Result<()> {
        let _lock = self.lock()?;
        let r = self.registry()?;
        ensure!(
            self.server()? == r.server_instance,
            "server identity changed"
        );
        ensure!(
            self.clients()?.iter().any(|v| v == client),
            "client identity token not present on managed server"
        );
        let target = client.split('|').next().context("invalid client token")?;
        ensure!(
            target
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "/_.-".contains(c)),
            "unsupported client name"
        );
        self.tm(&["detach-client", "-t", target])?;
        Ok(())
    }
    pub fn doctor(&self) -> serde_json::Value {
        let version = self.backend().version().unwrap_or_else(|e| e.to_string());
        let (written_by, writer_warning) = match self.registry() {
            Ok(r) => {
                let warning = match r.written_by.as_deref() {
                    None => Some("written_by_missing"),
                    Some(v) if v != VERSION => Some("written_by_differs"),
                    _ => None,
                };
                (r.written_by, warning)
            }
            Err(_) => (None, Some("registry_unreadable")),
        };
        serde_json::json!({"web_warning":crate::web::docs::Config::load().ignored_docs_token_file.then_some(crate::web::docs::IGNORED_DOCS_TOKEN),"registry_written_by":written_by,"registry_writer_warning":writer_warning,"tmux":version,"state":self.state,"socket":self.state.join("tmux.sock"),"connection":self.server().ok(),"server_start":start_gate(start_env_setting().as_deref(), server_start::command().ok().flatten().is_some(), |k| std::env::var(k).ok()),"platform":std::env::consts::OS,"task_adapter":"generic = unknown; synthetic fixture only","security_boundary":false,"requires":"tmux >=3.0a pane options; Linux /proc process generation checks","scope":"isolated prototype; not production certified"})
    }
    fn audit(&self, action: &str, run: &str, result: &str) -> Result<()> {
        let file = self.state.join("audit.jsonl");
        if fs::metadata(&file)
            .map(|m| m.len() > 1024 * 1024)
            .unwrap_or(false)
        {
            fs::rename(&file, self.state.join("audit.previous.jsonl"))?;
        }
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(file)?;
        let mut line =
            serde_json::json!({"time":now(),"action":action,"run_id":run,"result":result});
        if let Some(actor) = action::current_actor() {
            line["actor"] = actor.into();
        }
        // One write: a JSON value's Display writes token by token.
        f.write_all(format!("{line}\n").as_bytes())?;
        Ok(())
    }
}
fn ensure_fixture_command(argv: &[String]) -> Result<()> {
    ensure!(
        argv.len() >= 2 && argv[1] == "worker",
        "synthetic adapter requires the bundled pctl worker command"
    );
    ensure!(
        fs::canonicalize(&argv[0]).context("synthetic fixture executable unavailable")?
            == fs::canonicalize(std::env::current_exe()?)?,
        "synthetic adapter requires this pctl executable, not an arbitrary harness"
    );
    Ok(())
}
/// This program's file, its size and modified time.
pub(crate) fn exe_stamp() -> Option<(PathBuf, u64, std::time::SystemTime)> {
    let path = std::env::current_exe().ok()?;
    let (len, modified) = exe_meta(&path)?;
    Some((path, len, modified))
}
pub(crate) fn exe_meta(path: &std::path::Path) -> Option<(u64, std::time::SystemTime)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()?))
}

fn native_input() -> String {
    "native".into()
}
fn ensure_terminal_input(r: &Registry, agent: &str) -> Result<()> {
    let a = r
        .agents
        .iter()
        .find(|a| a.id == agent)
        .context("agent not found")?;
    ensure!(
        a.input_mode == "terminal-line",
        "unsupported: terminal input is disabled; use the native pane or explicitly configure terminal-line while stopped"
    );
    Ok(())
}
/// Carrier lineage marker and the prefix scrubbed from newly started panes. Read once per process.
pub(crate) fn start_env() -> Option<&'static String> {
    static START: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    START
        .get_or_init(|| start_env_setting().filter(|v| valid_env_name(v)))
        .as_ref()
}
/// `[server] start_env` as written in config.toml, valid or not.
fn start_env_setting() -> Option<String> {
    let text = fs::read_to_string(app::keys::config_path()?).ok()?;
    app::keys::section(&text, "server")
        .into_iter()
        .find(|(k, _)| k == "start_env")
        .map(|(_, v)| v)
}
fn valid_env_name(v: &str) -> bool {
    !v.is_empty()
        && v.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}
/// A carrier marker permits direct startup; other callers need its configured command.
fn start_gate(
    setting: Option<&str>,
    has_command: bool,
    get: impl Fn(&str) -> Option<String>,
) -> serde_json::Value {
    let name = setting.filter(|v| valid_env_name(v));
    let inside = name.map(|name| get(name).as_deref() == Some("1"));
    let allowed = setting.is_none()
        || has_command
        || inside == Some(true)
        || get("PCTL_STANDALONE").as_deref() == Some("1")
        || get("PCTL_STARTING_SERVER").as_deref() == Some("1");
    serde_json::json!({"allowed":allowed,"reason":if allowed {"server startup is available"} else {"configure [server] start_command to start outside the carrier"},"start_env":name,"var_value_is_one":inside})
}
/// Keep when the run of `agent` started and ended, for the start that follows it (a start whose
/// saved conversation the harness does not know looks for what this run wrote).
fn note_run_end(r: &mut Registry, agent: &str) {
    let Some(started) = r
        .runs
        .iter()
        .find(|x| x.agent_id == agent)
        .map(|x| x.started_at)
    else {
        return;
    };
    if let Some(a) = r.agents.iter_mut().find(|a| a.id == agent) {
        a.extra.insert(
            "last_run".into(),
            serde_json::json!({"started_at": started, "ended_at": now()}),
        );
    }
}
/// An agent session is the caller (`PCTL_AGENT_ID`): what it reads into its context defaults to the
/// lean form (`context budget`); a person, or `--full`, gets the whole.
pub fn agent_is_calling() -> bool {
    std::env::var("PCTL_AGENT_ID").is_ok_and(|v| !v.is_empty())
}
/// Stable error categories for machine callers; human detail is retained.
pub fn error_code(message: &str) -> &'static str {
    if message == crate::bridge::INPUT_OFF {
        return "busy";
    }
    for code in [
        "capability_denied",
        "nested_harness",
        "no_agent",
        "ownership_denied",
        "outcome_required",
        "launch_limit",
        "orchestration_capacity",
        "server_start_failed",
        "server_start_timeout",
        "conversation_unknown",
        "main_live",
        "stale_dialog",
        "stale_session",
        "not_a_choice",
        "send_record_expired",
        "send_receipt_limit",
    ] {
        if message.contains(code) {
            return code;
        }
    }
    if message.contains("ambiguous_role") {
        "ambiguous_role"
    } else if message.contains("context_missing") {
        "context_missing"
    } else if message.contains("context_mismatch") {
        "context_mismatch"
    } else if message.contains("idempotency_conflict") {
        "idempotency_conflict"
    } else if message.contains("cross-project") {
        "cross_project"
    } else if message.contains("stale_run") {
        "stale_run"
    } else if message.contains("outcome_unknown") || message.contains("do not retry") {
        "outcome_unknown"
    } else if message.contains("unsupported") {
        "unsupported"
    } else if message.contains("copy/other mode") {
        "pane_in_mode"
    } else if message.contains("synchronize-panes") {
        "synchronized_input"
    } else if message.contains("identity")
        || message.contains("controls locked")
        || message.contains("outside registered project")
    {
        "target_unverified"
    } else if message.contains("existing run")
        || message.contains("current run")
        || message.contains("unresolved launch")
    {
        "state_conflict"
    } else if message.contains("not found") {
        "not_found"
    } else {
        "operation_failed"
    }
}
fn validate_name(name: &str) -> Result<()> {
    ensure!(!name.trim().is_empty(), "name must not be blank");
    ensure!(
        name.len() <= 256 && !name.chars().any(char::is_control),
        "name must be at most 256 bytes with no control characters"
    );
    Ok(())
}
fn validate_argv(argv: &[String]) -> Result<()> {
    ensure!(
        !argv.is_empty() && !argv[0].trim().is_empty(),
        "argv must have an executable"
    );
    ensure!(argv.iter().all(|a| !a.contains('\0')), "argv contains NUL");
    Ok(())
}
/// Split an explicit launch command into literal argv. Quotes and backslashes
/// group text; variables, globs, pipes, redirects and substitutions never expand.
pub fn parse_command(text: &str) -> Result<Vec<String>> {
    let mut result = vec![];
    let mut token = String::new();
    let mut quote = None;
    let mut escaped = false;
    let mut present = false;
    for ch in text.chars() {
        if escaped {
            token.push(ch);
            escaped = false;
            present = true;
        } else if ch == '\\' && quote != Some('\'') {
            escaped = true;
            present = true;
        } else if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                token.push(ch);
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
            present = true;
        } else if ch.is_whitespace() {
            if present {
                result.push(std::mem::take(&mut token));
                present = false;
            }
        } else {
            token.push(ch);
            present = true;
        }
    }
    ensure!(
        !escaped && quote.is_none(),
        "unfinished quote or backslash in command"
    );
    if present {
        result.push(token);
    }
    validate_argv(&result)?;
    Ok(result)
}
fn valid_native_id(id: &str, prefix: char) -> bool {
    id.starts_with(prefix) && id.len() > 1 && id[1..].chars().all(|c| c.is_ascii_digit())
}
fn check_identity(run: &Run, p: &Pane) -> Result<()> {
    ensure!(
        p.run == run.id && p.agent == run.agent_id && p.project == run.project_id,
        "pane metadata mismatch; controls locked"
    );
    ensure!(
        p.session == run.session,
        "pane moved outside registered project; controls locked"
    );
    ensure!(
        // tmux 3.8 reports an empty pane_pid once the pane is dead.
        p.pid == run.pid || (p.dead && p.pid.is_empty()),
        "process identity changed (external respawn); controls locked"
    );
    Ok(())
}
fn process_ended(run: &Run) -> Result<bool> {
    if let Ok(start) = process_start(&run.pid) {
        return Ok(start != run.process_start);
    }
    #[cfg(target_os = "macos")]
    {
        let out = crate::child_command("/bin/ps")
            .args(["-p", &run.pid, "-o", "pid="])
            .output()?;
        ensure!(
            out.status.code() == Some(1) && out.stdout.is_empty(),
            "old process state unknown; no new run created"
        );
        Ok(true)
    }
    #[cfg(not(target_os = "macos"))]
    {
        match fs::metadata(format!("/proc/{}", run.pid)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
            _ => bail!("old process state unknown; no new run created"),
        }
    }
}
/// The app started again in place (`exec`) leaves behind the children its earlier image had
/// running: it waited for each on a thread that `exec` ended, so each one that ends stays a
/// zombie. Called before this image starts a child of its own, so every child found is one of
/// those; only their PIDs are waited for, on a thread of its own, until the caller's deadline.
pub fn reap_inherited_children(within: Duration) {
    let pids = own_children();
    if !pids.is_empty() {
        std::thread::spawn(move || reap(pids, within));
    }
}
/// Wait for these children (none of them waited for elsewhere) until they all ended or `within`.
fn reap(mut pids: Vec<libc::pid_t>, within: Duration) {
    let end = std::time::Instant::now() + within;
    while !pids.is_empty() && std::time::Instant::now() < end {
        // SAFETY: waitpid on one PID with WNOHANG; the status is a local.
        pids.retain(|&p| unsafe { libc::waitpid(p, &mut 0, libc::WNOHANG) } == 0);
        if !pids.is_empty() {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}
/// The PIDs of this process's children.
#[cfg(target_os = "macos")]
fn own_children() -> Vec<libc::pid_t> {
    let mut pids: Vec<libc::pid_t> = vec![0; 4096];
    let bytes = pids.len() * std::mem::size_of::<libc::pid_t>();
    // SAFETY: the buffer holds `bytes` bytes; the call returns how many PIDs it wrote.
    let n = unsafe {
        libc::proc_listchildpids(
            libc::getpid(),
            pids.as_mut_ptr().cast(),
            libc::c_int::try_from(bytes).unwrap_or(libc::c_int::MAX),
        )
    };
    pids.truncate(usize::try_from(n).unwrap_or(0));
    pids.retain(|p| *p > 0);
    pids
}
/// The PIDs of this process's children: the processes whose stat names us as parent.
#[cfg(not(target_os = "macos"))]
fn own_children() -> Vec<libc::pid_t> {
    let me = std::process::id().to_string();
    let Ok(dir) = fs::read_dir("/proc") else {
        return vec![];
    };
    dir.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<libc::pid_t>().ok())
        .filter(|pid| {
            fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                // `pid (comm) state ppid ...`: comm may hold spaces and parentheses.
                stat.rsplit_once(") ")
                    .and_then(|(_, rest)| rest.split(' ').nth(1))
                    == Some(me.as_str())
            })
        })
        .collect()
}
/// `process_start`, kept per PID by the long-lived app and bridge, which ask on every list: `ps`
/// runs once per process instead (on macOS). A PID that is gone is forgotten when asked about.
// shortcut: a PID handed to another process between two questions keeps the old start time; the
// OS does not give a freed PID back at once. Key on a kernel start time if that matters.
pub(crate) fn process_start_cached(pid: &str) -> Option<String> {
    static STARTS: std::sync::Mutex<std::collections::BTreeMap<String, String>> =
        std::sync::Mutex::new(std::collections::BTreeMap::new());
    let alive = pid_alive(pid);
    let mut starts = STARTS.lock().unwrap_or_else(|e| e.into_inner());
    if !alive {
        starts.remove(pid);
        return None;
    }
    if let Some(s) = starts.get(pid) {
        return Some(s.clone());
    }
    let s = process_start(pid).ok()?;
    // Processes asked about once and never again (a closed pane) would pile up.
    if starts.len() >= 1024 {
        starts.clear();
    }
    starts.insert(pid.to_string(), s.clone());
    Some(s)
}
/// Whether a process with this PID exists (one of another user counts). False for what is not a PID.
pub(crate) fn pid_alive(pid: &str) -> bool {
    pid.parse::<libc::pid_t>().is_ok_and(|p| {
        // SAFETY: signal 0 only checks that the process exists; nothing is sent.
        p > 0
            && (unsafe { libc::kill(p, 0) } == 0
                || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
    })
}
/// The process's start time as `ps -o lstart=` prints it in the C locale (`Wed Oct  1 08:22:50
/// 2026`, local time, whole seconds): the form runs have always stored, so they still match. Read
/// from the kernel (`proc_pidinfo`) instead of starting `ps` once per session on every list; the
/// kernel answers that only for this user's processes, so another user's (root's) goes to `ps`.
#[cfg(target_os = "macos")]
fn process_start(pid: &str) -> Result<String> {
    ensure!(pid.chars().all(|c| c.is_ascii_digit()), "invalid pid");
    let pid: libc::c_int = pid.parse().context("invalid pid")?;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>())?;
    // SAFETY: the buffer is a proc_bsdinfo of `size` bytes; the call writes at most that many.
    let got = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if got != size {
        return ps_lstart(pid);
    }
    // SAFETY: the call filled all `size` bytes.
    let started = unsafe { info.assume_init() }.pbi_start_tvsec;
    lstart(libc::time_t::try_from(started)?)
}
#[cfg(target_os = "macos")]
fn ps_lstart(pid: libc::c_int) -> Result<String> {
    let out = crate::child_command("/bin/ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .env("LC_ALL", "C")
        .output()?;
    let s = String::from_utf8(out.stdout)?.trim().to_string();
    ensure!(
        out.status.success() && !s.is_empty(),
        "missing process starttime"
    );
    Ok(s)
}
/// `seconds` as `ps -o lstart=` prints it in the C locale: `%a %b %e %H:%M:%S %Y`, local time.
#[cfg(target_os = "macos")]
fn lstart(seconds: libc::time_t) -> Result<String> {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    // SAFETY: both pointers are valid for the call; localtime_r fills `tm` or returns null.
    ensure!(
        !unsafe { libc::localtime_r(&seconds, tm.as_mut_ptr()) }.is_null(),
        "missing process starttime"
    );
    // SAFETY: localtime_r succeeded, so `tm` is filled.
    let tm = unsafe { tm.assume_init() };
    let day = usize::try_from(tm.tm_wday).ok().and_then(|d| DAYS.get(d));
    let month = usize::try_from(tm.tm_mon).ok().and_then(|m| MONTHS.get(m));
    let (Some(day), Some(month)) = (day, month) else {
        bail!("missing process starttime");
    };
    Ok(format!(
        "{day} {month} {:>2} {:02}:{:02}:{:02} {}",
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        i64::from(tm.tm_year) + 1900
    ))
}
#[cfg(not(target_os = "macos"))]
fn process_start(pid: &str) -> Result<String> {
    let raw = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let fields = raw
        .rsplit_once(')')
        .context("invalid /proc stat")?
        .1
        .split_whitespace()
        .collect::<Vec<_>>();
    Ok(fields
        .get(19)
        .context("missing process starttime")?
        .to_string())
}
/// A run's context figures (percent used): the first one seen while it read idle, and the latest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct RunContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_start: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now: Option<u8>,
}
impl Core {
    /// The context figures of runs, by run ID, from `context.json`. They live outside the
    /// registry: they change while agents work, and a registry change makes every list read every
    /// screen again.
    pub(crate) fn contexts(&self) -> std::collections::BTreeMap<String, RunContext> {
        fs::read(self.state.join("context.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }
    /// Write them: a temp file and a rename, no disk flush (a figure lost in a crash is read again
    /// off the screen).
    pub(crate) fn save_contexts(
        &self,
        contexts: &std::collections::BTreeMap<String, RunContext>,
    ) -> Result<()> {
        let path = self.state.join("context.json");
        Ok(atomic::write(
            &path,
            &serde_json::to_vec(contexts)?,
            0o600,
            atomic::Flush::No,
        )?)
    }
}
/// Lay the figures of `contexts` over the runs of `r`. A run the file does not know keeps what a
/// registry from before held for it.
pub(crate) fn with_contexts(
    r: &mut Registry,
    contexts: &std::collections::BTreeMap<String, RunContext>,
) {
    for run in &mut r.runs {
        if let Some(c) = contexts.get(&run.id) {
            (run.context_at_start, run.context_now) = (c.at_start, c.now);
        }
    }
}

fn atomic_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    // One write: serializing into the file made one system call per token, which under load took
    // most of a second for a 20 KB file, often with the registry lock held.
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    Ok(atomic::write(
        path,
        &bytes,
        0o600,
        atomic::Flush::FileAndFolder,
    )?)
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct SyntheticEvent {
    run_id: String,
    state: String,
    observed_at: u64,
}
fn read_event(p: &Path) -> Result<SyntheticEvent> {
    Ok(serde_json::from_slice(&fs::read(p)?)?)
}
/// Test-only harness. Its events are never interpreted as a real model adapter.
pub fn worker(label: &str, tick_ms: u64) -> Result<()> {
    let run = std::env::var("PCTL_RUN_ID").unwrap_or_else(|_| "standalone".into());
    let event = std::env::var("PCTL_EVENT_FILE").ok();
    let mut state = "waiting_input".to_string();
    let emit = |state: &str| -> Result<()> {
        if let Some(p) = &event {
            atomic_json(
                Path::new(p),
                &SyntheticEvent {
                    run_id: run.clone(),
                    state: state.into(),
                    observed_at: now(),
                },
            )?;
        }
        Ok(())
    };
    println!("PCTL SYNTHETIC {label} run={run}");
    println!("Fixture only. echo TEXT | work | approval | complete | exit N");
    emit(&state)?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::stdin().lock().lines() {
            match line {
                Ok(s) => {
                    if tx.send(s).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    let mut n = 0;
    loop {
        match rx.recv_timeout(std::time::Duration::from_millis(if tick_ms == 0 {
            1000
        } else {
            tick_ms
        })) {
            Ok(line) => {
                println!("RECEIVED run={run} {line}");
                if let Some(code) = line.strip_prefix("exit ") {
                    std::process::exit(code.parse().unwrap_or(1));
                }
                state = match line.as_str() {
                    "work" => "working",
                    "approval" => "waiting_approval",
                    "complete" => "completed",
                    _ => "waiting_input",
                }
                .into();
                emit(&state)?;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                emit(&state)?;
                if tick_ms > 0 {
                    n += 1;
                    println!("tick={n} run={run}");
                }
            }
            Err(_) => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_json_file_written_at_once_has_the_bytes_the_streaming_writer_made() {
        let d = tempfile::tempdir().unwrap();
        let value = serde_json::json!({"a": [1, 2, {"b": "c\nd é"}], "e": null, "f": 1.5});
        let path = d.path().join("v.json");
        super::atomic_json(&path, &value).unwrap();
        let mut streamed = vec![];
        serde_json::to_writer_pretty(&mut streamed, &value).unwrap();
        streamed.push(b'\n');
        assert_eq!(std::fs::read(&path).unwrap(), streamed);
        // The audit line too: one write of what `writeln!` made.
        let core = super::Core::new(d.path().join("s"), "tmux".into()).unwrap();
        core.audit("start", "run-1", "ok").unwrap();
        let line = std::fs::read_to_string(d.path().join("s/audit.jsonl")).unwrap();
        let v: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(line, format!("{v}\n"));
    }
    #[test]
    fn the_start_up_sweep_clears_old_temps_in_the_state_and_keeps_new_ones() {
        let d = tempfile::tempdir().unwrap();
        let core = super::Core::new(d.path().join("s"), "tmux".into()).unwrap();
        let queue = core.state.join("tell/queue/w");
        std::fs::create_dir_all(&queue).unwrap();
        let (old, old_style, fresh) = (
            atomic::temp_of(&queue.join("1.json")),
            queue.join("2.tmp"),
            atomic::temp_of(&core.state.join("registry.json")),
        );
        let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for p in [&old, &old_style, &fresh] {
            std::fs::write(p, "{").unwrap();
        }
        for p in [&old, &old_style] {
            std::fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(long_ago)
                .unwrap();
        }
        core.sweep_temps();
        assert!(!old.exists() && !old_style.exists() && fresh.exists());
    }
    /// Every Core entry that starts, stops, restarts, removes, refreshes or closes a session takes
    /// the session's operation lock; while another action holds it, each one refuses `busy`. The
    /// `_locked` steps (they run under the registry lock) refuse at once instead of waiting.
    #[test]
    fn every_path_that_changes_a_run_takes_the_session_operation_lock() {
        let d = tempfile::tempdir().unwrap();
        let core = super::Core::new(d.path().join("s"), "tmux".into()).unwrap();
        let p = core.register_project("demo", d.path()).unwrap();
        let a = core
            .register_agent(&p.id, "w", d.path(), vec!["/bin/true".into()], "generic")
            .unwrap();
        let held = core.op_lock(&a.id).unwrap();
        let busy = |what: &str, e: anyhow::Result<()>| {
            let e = format!("{:#}", e.unwrap_err());
            assert!(e.starts_with("busy:"), "{what}: {e}");
        };
        std::thread::scope(|s| {
            s.spawn(|| {
                OP_WAIT_MS.set(200);
                busy("start", core.start(&a.id).map(drop));
                busy("terminate", core.terminate(&a.id, "r").map(drop));
                busy("restart", core.restart(&a.id, "r", false).map(drop));
                busy(
                    "restart_fresh",
                    core.restart_fresh(&a.id, "r", false).map(drop),
                );
                busy("remove", core.session_remove("w").map(drop));
                busy("refresh", core.session_refresh("w").map(drop));
                busy(
                    "close",
                    core.session_close_with("w", None, None, true, session::Closer::Person)
                        .map(drop),
                );
                busy(
                    "drop_lost_run",
                    core.drop_lost_run(&a, &crate::policy::Seen::default())
                        .map(drop),
                );
                // under the registry lock, nothing waits
                let _lock = core.lock().unwrap();
                let mut r = core.registry().unwrap();
                busy(
                    "terminate_locked",
                    core.terminate_locked(&mut r, &a.id, "r"),
                );
                busy(
                    "restart_locked",
                    core.restart_locked(&_lock, &mut r, &a.id, "r", None, false, false)
                        .map(drop),
                );
                busy(
                    "start_locked",
                    core.start_locked(&_lock, &mut r, &a.id, None).map(drop),
                );
            });
        });
        drop(held);
    }

    #[test]
    fn the_machine_id_is_made_once_private_and_the_same_for_every_process() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let state = d.path().join("s");
        let ids: Vec<String> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        super::Core::new(state.clone(), "tmux".into())
                            .unwrap()
                            .machine_id()
                            .unwrap()
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(ids.iter().all(|i| *i == ids[0]), "{ids:?}");
        assert!(uuid::Uuid::parse_str(&ids[0]).is_ok());
        let path = state.join("machine-id");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::read_dir(&state)
                .unwrap()
                .filter(|e| atomic::is_old_temp(&e.as_ref().unwrap().file_name().to_string_lossy()))
                .count(),
            0,
            "no temp file left"
        );
        let core = super::Core::new(state.clone(), "tmux".into()).unwrap();
        assert_eq!(core.machine_id().unwrap(), ids[0], "kept across restarts");
        // Another state is another computer.
        let other = super::Core::new(d.path().join("t"), "tmux".into()).unwrap();
        assert_ne!(other.machine_id().unwrap(), ids[0]);
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn a_start_time_from_the_kernel_is_what_ps_prints() {
        let ps = |pid: &str| {
            let out = crate::child_command("/bin/ps")
                .args(["-o", "lstart=", "-p", pid])
                .env("LC_ALL", "C")
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        // One started this second, this test, its parent, and launchd (root's: the kernel refuses
        // it to us, so `ps` answers).
        let mut child = crate::child_command("/bin/sleep").arg("5").spawn().unwrap();
        let pids = [
            child.id().to_string(),
            std::process::id().to_string(),
            std::os::unix::process::parent_id().to_string(),
            "1".to_string(),
        ];
        for pid in &pids {
            assert_eq!(super::process_start(pid).unwrap(), ps(pid), "pid {pid}");
        }
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            super::process_start(&pids[0]).is_err(),
            "a reaped process has none"
        );
        assert!(super::process_start("12x").is_err());
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn lstart_is_the_c_locale_date_format() {
        // Days of one and two digits, both ends of the year, and the epoch.
        for t in [
            0,
            1_760_000_000,
            1_767_225_599,
            1_767_225_600,
            1_792_512_000,
        ] {
            let out = crate::child_command("/bin/date")
                .args(["-r", &t.to_string(), "+%c"])
                .env("LC_ALL", "C")
                .output()
                .unwrap();
            let date = String::from_utf8(out.stdout).unwrap().trim().to_string();
            assert_eq!(super::lstart(t).unwrap(), date, "{t}");
        }
    }
    #[test]
    fn children_an_earlier_image_left_are_found_and_reaped() {
        // A child nobody waits for, as one left by the image before an in-place restart.
        let child = crate::child_command("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = libc::pid_t::try_from(child.id()).unwrap();
        std::mem::forget(child);
        // SAFETY: signal 0 only checks that the process exists (a zombie still does).
        let exists = || unsafe { libc::kill(pid, 0) } == 0;
        std::thread::sleep(Duration::from_millis(200));
        assert!(exists(), "ended but not waited for: still there");
        assert!(super::own_children().contains(&pid), "listed as ours");
        super::reap(vec![pid], Duration::from_secs(5));
        assert!(!exists(), "reaped: gone");
        assert!(!super::own_children().contains(&pid));
    }
    #[test]
    fn a_kept_start_time_is_the_process_own_and_a_gone_process_has_none() {
        let me = std::process::id().to_string();
        assert_eq!(
            super::process_start_cached(&me),
            super::process_start(&me).ok()
        );
        assert!(super::process_start_cached(&me).is_some(), "kept");
        let mut child = crate::child_command("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("sh starts");
        let pid = child.id().to_string();
        let _ = super::process_start_cached(&pid);
        child.wait().expect("sh ends");
        assert_eq!(super::process_start_cached(&pid), None, "a gone process");
        assert_eq!(super::process_start_cached("0"), None);
        assert_eq!(super::process_start_cached("x1"), None);
    }
    #[test]
    fn doctor_reports_direct_carrier_and_delegated_startup() {
        assert_eq!(start_gate(None, false, |_| None)["allowed"], true);
        for setting in [Some("GATE_ENV"), Some(""), Some("lower")] {
            assert_eq!(start_gate(setting, false, |_| None)["allowed"], false);
            assert_eq!(start_gate(setting, true, |_| None)["allowed"], true);
        }
        assert_eq!(
            start_gate(Some("GATE_ENV"), false, |key| (key == "GATE_ENV")
                .then(|| "1".into()))["allowed"],
            true
        );
        let result = start_gate(Some("GATE_ENV"), false, |_| Some("/private/value".into()));
        assert_eq!(result["allowed"], false);
        assert!(!result.to_string().contains("/private/value"));
    }
    #[test]
    fn migration_refuses_symlinks_without_tightening_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::write(&outside, b"unchanged").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o644)).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(private_path(&link, false).is_err());
        assert_eq!(
            fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
            0o644
        );
        let broken = dir.path().join("broken");
        let absent = dir.path().join("absent");
        std::os::unix::fs::symlink(&absent, &broken).unwrap();
        assert!(private_write(&broken, b"private").is_err());
        assert!(!absent.exists());
    }
    #[test]
    fn known_credentials_are_masked_before_diagnostic_formatting() {
        assert_eq!(
            super::redact_credential(
                "echo CREDENTIAL-CANARY and CREDENTIAL-CANARY",
                "CREDENTIAL-CANARY"
            ),
            "echo [redacted] and [redacted]"
        );
        assert_eq!(
            super::redact_credential("a quoted \"clé\"", "clé"),
            "a quoted \"[redacted]\""
        );
        assert_eq!(
            super::redact_credential("no credential", ""),
            "no credential"
        );
    }
    use super::*;
    #[test]
    fn guard_refuses_missing_current_run_before_profile_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path().join("state"), "/missing-tmux".into()).unwrap();
        let registry = core.registry().unwrap();
        for alive in [false, true] {
            assert_eq!(
                core.guard(&registry, "unknown", "run", alive)
                    .unwrap_err()
                    .to_string(),
                "no current run"
            );
        }
        for error in [
            core.terminate("unknown", "run").unwrap_err(),
            core.restart("unknown", "run", false).unwrap_err(),
        ] {
            assert_eq!(error.to_string(), "no current run");
        }
        assert_eq!(
            core.start("unknown").unwrap_err().to_string(),
            "agent not found"
        );
        assert_eq!(core.registry().unwrap(), registry);
    }
    #[test]
    fn tmux_protocol_is_utf8_even_without_a_locale() {
        let core = Core {
            state: PathBuf::from("/tmp/test-state"),
            tmux: PathBuf::from("/usr/bin/tmux"),
            allow_shell_creation: true,
        };
        let cmd = core.backend().tmux_cmd();
        assert_eq!(cmd.get_args().next().unwrap(), "-u");
        assert!(cmd.get_envs().any(|(k, v)| k == "TMUX" && v.is_none()));
    }
    #[test]
    fn native_ids_never_accept_implicit_targets() {
        assert!(valid_native_id("$12", '$'));
        assert!(valid_native_id("%0", '%'));
        for value in ["", "$", "$1;", "wrong", "$-1"] {
            assert!(!valid_native_id(value, '$'));
        }
    }
    #[test]
    fn quoting_roundtrip() {
        for s in [
            "a;b",
            "semi;",
            "'double\"",
            "line\nnext",
            "#{pane_id}",
            "한글 경로",
            "-x",
            "back\\slash",
        ] {
            let script = format!("printf %s {}", shell_quote(s));
            let out = crate::child_command("/bin/sh")
                .args(["-c", &script])
                .output()
                .unwrap();
            assert_eq!(String::from_utf8(out.stdout).unwrap(), s);
        }
    }
    #[test]
    fn names_not_identity() {
        let d = tempfile::tempdir().unwrap();
        let c = Core::new(d.path().join("state"), "tmux".into()).unwrap();
        let a = c.register_project("same", d.path()).unwrap();
        let b = c.register_project("same", d.path()).unwrap();
        assert_ne!(a.id, b.id);
        c.rename_project(&a.id, "다른 이름").unwrap();
        assert_eq!(c.registry().unwrap().projects[0].id, a.id);
    }
    #[test]
    fn registry_preserves_unknown_fields_at_every_persisted_level() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path().into(), "/missing-tmux".into()).unwrap();
        let build = serde_json::json!({"resolved_path":"/harness", "size":1,
            "mtime_seconds":1, "mtime_nanoseconds":2, "inode":3, "device":4,
            "future_build":{"nested":[1,null,"kept"]}});
        let mut original = serde_json::json!({"schema_version":1, "server_instance":"server",
            "future_registry":{"enabled":true},
            "projects":[{"id":"project", "name":"p", "root":"/p", "future_project":42}],
            "agents":[{"id":"agent", "project_id":"project", "name":"a", "cwd":"/p",
                "argv":["claude"], "adapter":"generic", "input_mode":"native", "collaboration_mode":"disabled",
                "protected":false, "future_agent":["kept"],
                "worktree":{"repo":"/p", "branch":"work", "base":"main", "future_worktree":false}}],
            "runs":[{"id":"run", "agent_id":"agent", "project_id":"project", "server_instance":"server",
                "session":"$1", "pane":"%1", "window":"@1", "pid":"1", "process_start":"birth", "started_at":1,
                "running_build":build, "future_run":"kept"}]});
        original["runs"][0]["running_build"]["interpreter"] =
            original["runs"][0]["running_build"].clone();
        let registry: Registry = serde_json::from_value(original.clone()).unwrap();
        core.save(&registry).unwrap();
        core.rename_project("project", "renamed").unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join("registry.json")).unwrap()).unwrap();
        for pointer in [
            "/future_registry",
            "/projects/0/future_project",
            "/agents/0/future_agent",
            "/agents/0/worktree/future_worktree",
            "/runs/0/future_run",
            "/runs/0/running_build/future_build",
            "/runs/0/running_build/interpreter/future_build",
        ] {
            assert_eq!(
                saved.pointer(pointer),
                original.pointer(pointer),
                "{pointer}"
            );
        }
        let mut changed = saved;
        changed["runs"][0]["future_run"] = serde_json::json!("changed");
        assert_ne!(
            core.registry().unwrap(),
            serde_json::from_value::<Registry>(changed).unwrap()
        );
    }
    #[test]
    fn registry_writer_stamp_exposes_legacy_and_other_writers() {
        #[derive(Serialize, Deserialize)]
        struct OldRegistry {
            schema_version: u32,
            server_instance: String,
            projects: Vec<Project>,
            agents: Vec<Agent>,
            runs: Vec<Run>,
        }
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path().into(), "/missing-tmux".into()).unwrap();
        let file = dir.path().join("registry.json");
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(saved["written_by"], VERSION);
        assert!(core.doctor()["registry_writer_warning"].is_null());
        let old: OldRegistry = serde_json::from_value(saved).unwrap();
        fs::write(&file, serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(
            core.doctor()["registry_written_by"],
            serde_json::Value::Null
        );
        assert_eq!(
            core.doctor()["registry_writer_warning"],
            "written_by_missing"
        );
        core.save(&core.registry().unwrap()).unwrap();
        let mut other: serde_json::Value =
            serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        other["written_by"] = serde_json::json!("future-build");
        fs::write(&file, serde_json::to_vec(&other).unwrap()).unwrap();
        assert_eq!(core.doctor()["registry_written_by"], "future-build");
        assert_eq!(
            core.doctor()["registry_writer_warning"],
            "written_by_differs"
        );
    }
    #[test]
    fn atomic_registry_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let c = Core::new(d.path().into(), "tmux".into()).unwrap();
        assert_eq!(c.registry().unwrap().schema_version, 1);
        assert!(c.registry().unwrap().runs.is_empty());
    }
    #[test]
    fn missing_tmux_is_unknown() {
        let d = tempfile::tempdir().unwrap();
        let c = Core::new(d.path().into(), "/does-not-exist".into()).unwrap();
        let s = c.snapshot().unwrap();
        assert!(!s.connected);
        assert!(s.error.is_some());
    }
    #[test]
    fn command_parser_roundtrips_literal_argv_without_expansion() {
        let argv = vec![
            "/bin/echo",
            "one two",
            "",
            "'quoted'",
            "$HOME",
            "$(touch NEVER)",
            "a; b",
            "한국어",
            "back\\slash",
        ];
        let command = argv
            .iter()
            .map(|s| shell_quote(s))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(parse_command(&command).unwrap(), argv);
        assert_eq!(
            parse_command(r#"/bin/echo a\ b "c d""#).unwrap(),
            ["/bin/echo", "a b", "c d"]
        );
        for bad in ["", "   ", "''", "echo '", "echo \\"] {
            assert!(parse_command(bad).is_err(), "{bad}");
        }
    }
    #[test]
    fn legacy_profiles_default_to_native_input() {
        let a: Agent = serde_json::from_value(serde_json::json!({"id":"a","project_id":"p","name":"a","cwd":"/tmp","argv":["/bin/cat"],"adapter":"generic"})).unwrap();
        assert_eq!(a.input_mode, "native");
    }
    #[test]
    fn editing_harness_clears_only_the_other_harness_conversation() {
        let d = tempfile::tempdir().unwrap();
        let c = Core::new(d.path().join("state"), "tmux".into()).unwrap();
        let p = c.register_project("p", d.path()).unwrap();
        for (before, after, cleared) in [
            (vec!["opencode"], vec!["codex"], true),
            (vec!["codex"], vec!["claude"], true),
            (vec!["claude"], vec!["/bin/cat"], true),
            (
                vec!["env", "MODEL=x", "/bin/opencode"],
                vec!["opencode", "--standalone"],
                false,
            ),
            (vec!["claude"], vec!["claude", "--model", "x"], false),
        ] {
            let a = c
                .register_agent(
                    &p.id,
                    "profile",
                    d.path(),
                    before.into_iter().map(String::from).collect(),
                    "generic",
                )
                .unwrap();
            let mut r = c.registry().unwrap();
            r.agents
                .iter_mut()
                .find(|x| x.id == a.id)
                .unwrap()
                .conversation = Some("original-id".into());
            c.save(&r).unwrap();
            let (edited, flag) = c
                .update_agent(
                    &a.id,
                    "renamed",
                    d.path(),
                    after.into_iter().map(String::from).collect(),
                    "generic",
                )
                .unwrap();
            assert_eq!(flag, cleared);
            assert_eq!(
                edited.conversation.as_deref(),
                (!cleared).then_some("original-id")
            );
            assert_eq!(edited.id, a.id);
            assert_eq!(
                c.registry()
                    .unwrap()
                    .agents
                    .iter()
                    .find(|x| x.id == a.id)
                    .unwrap()
                    .conversation,
                edited.conversation
            );
        }
    }
    #[test]
    fn stopped_profile_edit_and_capability_changes_keep_identity() {
        let d = tempfile::tempdir().unwrap();
        let c = Core::new(d.path().join("state"), "tmux".into()).unwrap();
        let p = c.register_project("p", d.path()).unwrap();
        let a = c
            .register_agent(&p.id, "first", d.path(), vec!["/bin/cat".into()], "generic")
            .unwrap();
        assert!(
            c.paste_line(&a.id, "not-a-run", "text")
                .unwrap_err()
                .to_string()
                .contains("unsupported")
        );
        let (b, _) = c
            .update_agent(
                &a.id,
                "second",
                d.path(),
                vec!["/bin/echo".into(), "literal".into()],
                "generic",
            )
            .unwrap();
        assert_eq!(a.id, b.id);
        assert_eq!(b.name, "second");
        c.configure_input(&a.id, "terminal-line").unwrap();
        assert_eq!(c.registry().unwrap().agents[0].input_mode, "terminal-line");
        assert!(c.configure_input(&a.id, "automatic-approval").is_err());
        std::fs::write(c.state.join(format!("pending-{}.json", a.id)), "{}").unwrap();
        assert!(
            c.configure_input(&a.id, "native")
                .unwrap_err()
                .to_string()
                .contains("unresolved launch")
        );
        assert!(
            c.update_agent(
                &a.id,
                "third",
                d.path(),
                vec!["/bin/echo".into()],
                "generic"
            )
            .is_err()
        );
    }
    #[test]
    fn blank_names_and_executables_are_rejected() {
        let d = tempfile::tempdir().unwrap();
        let c = Core::new(d.path().join("state"), "tmux".into()).unwrap();
        for name in ["", "  ", "bad\nname", "escape\u{1b}"] {
            assert!(c.register_project(name, d.path()).is_err());
        }
        let p = c.register_project("p", d.path()).unwrap();
        assert!(
            c.register_agent(&p.id, "a", d.path(), vec!["".into()], "generic")
                .is_err()
        );
        assert!(
            c.register_agent(
                &p.id,
                "a",
                d.path(),
                vec!["/bin/echo".into(), "\u{0}".into()],
                "generic"
            )
            .is_err()
        );
    }
    #[test]
    fn terminal_line_rejects_multiline_and_control_bytes_before_tmux() {
        let d = tempfile::tempdir().unwrap();
        let c = Core::new(d.path().into(), "/does-not-exist".into()).unwrap();
        for text in ["", "hello\n", "hello\r", "hello\t", "hello\u{1b}", "\u{0}"] {
            assert!(
                c.paste_line("a", "r", text)
                    .unwrap_err()
                    .to_string()
                    .contains("printable")
            );
        }
        assert!(
            c.paste_line("a", "r", &"x".repeat(4097))
                .unwrap_err()
                .to_string()
                .contains("4096")
        );
    }
    #[test]
    fn batched_snapshot_requires_exact_marker_and_valid_pane_rows() {
        let expected = "12345678-1234-4321-8765-1234567890ab";
        let row = "$1\t@2\t%3\t123\t0\t\trun\tagent\tproject\t0\t0";
        let header = format!("@pctl_instance {expected}");
        let panes = parse_snapshot_panes(&format!("{header}\n{row}"), expected).unwrap();
        assert_eq!(panes.len(), 1);
        assert_eq!(panes[0].pane, "%3");
        assert_eq!(panes[0].run, "run");
        assert!(!panes[0].dead && !panes[0].in_mode && !panes[0].synchronized);
        for output in [
            format!("@pctl_instance wrong\n{row}"),
            format!("\n{row}"),
            header.clone(),
            format!("{header}\n"),
            format!("{header}\nshort\trow"),
            format!("{header}\\nforged\\trow\n{row}"),
            format!("{expected}\n{row}\n{row}"),
        ] {
            assert!(
                parse_snapshot_panes(&output, expected).is_err(),
                "{output:?}"
            );
        }
        assert!(
            parse_snapshot_panes(&format!("@pctl_instance invalid\n{row}"), "invalid").is_err()
        );
        assert_eq!(parse_panes(row).unwrap()[0].pane, "%3");
        // What tmux sent is in the error, control characters shown, so a failure explains itself.
        let e = format!("{:#}", parse_panes("short\trow\u{1b}[0m").unwrap_err());
        assert!(
            e.contains("2 fields") && e.contains(r"short\trow\u{1b}[0m"),
            "{e}"
        );
    }
    #[test]
    fn legacy_busy_messages_keep_operation_failed() {
        let misclassified: Vec<_> = [
            "busy:",
            "busy: unrelated operation",
            "busy: pane input is off for an unrelated operation",
            "busy: busy is working; close only a settled session, or stop one on purpose with `pctl agent terminate`",
            "busy: busy is working; wait or pass --force",
            "busy: input delivery in progress; retry rename",
            "busy: another action on this session is still running; ask again",
            "busy: pctl is typing a message into fixture; nothing sent; try again",
            "busy: pctl is typing a message into fixture; no keys sent; try again",
            "busy: a session with a recorded run is in use by another action; the server cannot be started without hiding it; nothing changed",
            "busy: pane input is held by a pctl delivery; no input sent",
            "busy: input refused; refusal audit failed",
        ]
        .into_iter()
        .filter(|message| error_code(message) != "operation_failed")
        .collect();
        assert!(misclassified.is_empty(), "{misclassified:?}");
    }
    #[test]
    fn stable_error_codes_preserve_safety_meanings() {
        assert_eq!(error_code("stale_run: mismatch"), "stale_run");
        assert_eq!(error_code(crate::bridge::INPUT_OFF), "busy");
        let refused = anyhow::anyhow!("arbitrary audit failure").context(format!(
            "{}; refusal audit failed",
            crate::bridge::INPUT_OFF
        ));
        assert_eq!(error_code(&format!("{refused:#}")), "operation_failed");
        for code in [
            "capability_denied",
            "ownership_denied",
            "launch_limit",
            "orchestration_capacity",
        ] {
            assert_eq!(error_code(&format!("{code}: rejected")), code);
        }
        assert_eq!(
            error_code("input_delivered but audit failed; do not retry"),
            "outcome_unknown"
        );
        assert_eq!(
            error_code("unsupported: terminal input is disabled"),
            "unsupported"
        );
        assert_eq!(error_code("pane is in copy/other mode"), "pane_in_mode");
        assert_eq!(
            error_code("synchronize-panes is enabled"),
            "synchronized_input"
        );
        assert_eq!(error_code("process identity changed"), "target_unverified");
    }
    #[test]
    fn synthetic_label_cannot_enable_input_to_arbitrary_harness() {
        let d = tempfile::tempdir().unwrap();
        let c = Core::new(d.path().join("state"), "tmux".into()).unwrap();
        let p = c.register_project("p", d.path()).unwrap();
        assert!(
            c.register_agent(&p.id, "bad", d.path(), vec!["/bin/cat".into()], "synthetic")
                .unwrap_err()
                .to_string()
                .contains("bundled")
        );
        assert!(
            c.register_agent(
                &p.id,
                "bad",
                d.path(),
                vec!["/bin/echo".into(), "worker".into()],
                "synthetic"
            )
            .unwrap_err()
            .to_string()
            .contains("this pctl executable")
        );
        let a = c
            .register_agent(
                &p.id,
                "good",
                d.path(),
                vec![
                    std::env::current_exe()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    "worker".into(),
                ],
                "synthetic",
            )
            .unwrap();
        assert!(
            c.update_agent(&a.id, "bad", d.path(), vec!["/bin/cat".into()], "synthetic")
                .is_err()
        );
    }
    #[test]
    fn admission_runs_without_registry_lock_and_rechecks_after_reacquisition() {
        let d = tempfile::tempdir().unwrap();
        let c = Core::new(d.path().join("state"), "tmux".into()).unwrap();
        let lock = c.lock().unwrap();
        c.outside_registry(&lock, || {
            let probe = c.lock_file()?;
            probe
                .try_lock_exclusive()
                .expect("admit must never wait under the registry lock");
            Ok(())
        })
        .unwrap();
        assert!(
            c.try_lock().unwrap().is_none(),
            "registry lock must be reacquired"
        );
        let error = c
            .outside_registry(&lock, || {
                let _other = c.lock()?;
                let mut r = c.registry()?;
                r.extra
                    .insert("changed_by_another_action".into(), serde_json::json!(true));
                c.save(&r)
            })
            .unwrap_err();
        assert!(
            error.downcast_ref::<AdmissionChanged>().is_some(),
            "{error:#}"
        );
        assert!(
            c.registry()
                .unwrap()
                .extra
                .contains_key("changed_by_another_action")
        );
    }

    #[test]
    fn held_registry_lock_times_out_instead_of_hanging() {
        let d = tempfile::tempdir().unwrap();
        let c = Core::new(d.path().join("state"), "tmux".into()).unwrap();
        let held = c.lock().unwrap();
        let begin = Instant::now();
        assert!(c.lock().unwrap_err().to_string().contains("lock timeout"));
        assert!(begin.elapsed() < Duration::from_secs(8));
        drop(held);
        assert!(c.lock().is_ok());
    }
    #[test]
    fn hung_command_has_deadline_and_removes_private_io_files() {
        let d = tempfile::tempdir().unwrap();
        let c = Core::new(d.path().join("state"), "tmux".into()).unwrap();
        let begin = Instant::now();
        let error = c
            .command_output(
                crate::child_command("/bin/sh").args(["-c", "exec sleep 10"]),
                None,
            )
            .unwrap_err();
        assert!(error.to_string().contains("outcome_unknown"));
        assert!(begin.elapsed() < Duration::from_secs(5));
        assert!(fs::read_dir(&c.state).unwrap().all(|e| {
            !e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("command-")
        }));
        let out = c
            .command_output(
                crate::child_command("/bin/cat").arg("-"),
                Some("한글 input".as_bytes()),
            )
            .unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), "한글 input");
    }
}
