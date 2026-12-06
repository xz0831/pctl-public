//! Every change a door asks of Core goes through `do_action`: the CLI (agent door) and the app and
//! bridge build an `Actor` at entry and hand over an `Action`. Local UIs retain a launching
//! session's identity; authenticated web requests act as a person. The rules that differ
//! by actor live here, once; the mechanisms stay in Core. Moved so far: the session family and
//! input (keys, paste, interrupt).
use crate::{
    Core,
    policy::{self, Facts, Mode, Permit, Request, Run, Said, Seen, Who},
    session::Closer,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Who acts. Built once, by the door, at entry.
#[derive(Clone, Debug)]
pub enum Actor {
    /// The app or the phone; `device` names the install.
    Person { device: String },
    /// A CLI call from inside a session; `id` is its `PCTL_AGENT_ID`.
    Agent { id: String },
    /// A harness nested below the session's own harness; its inherited id names only its parent.
    Child {
        id: String,
        process: crate::foreground::Child,
    },
    /// An orphaned runner carrying this run's context; it can report, never act as the session.
    Detached {
        id: String,
        process: crate::foreground::Detached,
    },
    /// An inherited/claimed id whose current run is not an ancestor of this process.
    Unbound { id: String },
    /// A CLI call from a person's own shell (no session).
    Shell,
    /// A terminal caller whose pane ancestry was established at bridge entry, without a session id.
    Unnamed,
    /// The owner's own automation.
    Auto { rule: &'static str },
}

impl Actor {
    /// A local UI keeps its launching session's identity. A person's shell opens a person door.
    pub(crate) fn at_terminal(core: &Core, device: String) -> Self {
        Self::from_env(core).terminal(core, device)
    }
    pub(crate) fn terminal(self, core: &Core, device: String) -> Self {
        match self {
            Self::Shell if !crate::app::agent_caller(core) => Self::Person { device },
            actor => actor,
        }
    }
    /// A bridge's immutable terminal role; request devices are supplied separately.
    pub(crate) fn at_bridge(self, in_pane: bool) -> Self {
        match self {
            Self::Shell if in_pane => Self::Unnamed,
            Self::Shell => Self::Person {
                device: "app".into(),
            },
            actor => actor,
        }
    }
    pub(crate) fn on_device(&self, device: String) -> Self {
        match self {
            Self::Person { .. } => Self::Person { device },
            actor => actor.clone(),
        }
    }
    /// The caller of a CLI command.
    pub fn from_env(core: &Core) -> Self {
        match std::env::var("PCTL_AGENT_ID") {
            Ok(id) if !id.is_empty() => core.registry().ok().map_or_else(
                || Actor::Unbound { id: id.clone() },
                |r| Self::resolve(core, &r, &id),
            ),
            _ => Actor::Shell,
        }
    }
    pub(crate) fn resolve(core: &Core, r: &crate::Registry, id: &str) -> Self {
        if Self::has_hermes_identity(r, id) {
            match Self::hermes_caller(core, r, id) {
                Ok(run) => match Self::for_run(r, id, Some(&run.id)) {
                    Actor::Detached { process, .. } if process.gateway => match process.child {
                        Some(process) => Actor::Child {
                            id: id.into(),
                            process,
                        },
                        None => Actor::Agent { id: id.into() },
                    },
                    other => other,
                },
                Err(_) => Actor::Unbound { id: id.into() },
            }
        } else {
            Self::for_id(r, id)
        }
    }
    fn has_hermes_identity(r: &crate::Registry, id: &str) -> bool {
        std::env::var_os("HERMES_SESSION_ID").is_some()
            && r.agents
                .iter()
                .any(|a| a.id == id && crate::session::harness(&a.argv) == "hermes")
    }
    fn hermes_caller<'a>(core: &Core, r: &'a crate::Registry, id: &str) -> Result<&'a crate::Run> {
        let profile = r
            .agents
            .iter()
            .find(|a| a.id == id)
            .context("session missing")?;
        ensure!(
            crate::session::harness(&profile.argv) == "hermes",
            "Hermes caller profile mismatch"
        );
        // Hermes freezes client_env at conversation creation, across PCTL restarts.
        let run = r
            .runs
            .iter()
            .find(|run| run.agent_id == id)
            .context("no current Hermes run")?;
        // An installed server runs tmux by its bare name from PATH, which has no file to resolve.
        let same_path = |name: &str, expected: &std::path::Path| {
            std::env::var_os(name).is_some_and(|claimed| {
                claimed == expected.as_os_str()
                    || std::fs::canonicalize(&claimed)
                        .ok()
                        .zip(std::fs::canonicalize(expected).ok())
                        .is_some_and(|(claimed, actual)| claimed == actual)
            })
        };
        ensure!(
            same_path("PCTL_STATE", &core.state) && same_path("PCTL_TMUX", &core.tmux),
            "Hermes launcher context mismatch"
        );
        ensure!(
            std::env::var("PCTL_PROJECT_ID").is_ok_and(|p| p == profile.project_id),
            "Hermes project mismatch"
        );
        core.guard(r, id, &run.id, true)?;
        let title = profile
            .conversation
            .as_deref()
            .context("Hermes conversation missing")?;
        let session = std::env::var("HERMES_SESSION_ID")?;
        ensure!(
            crate::conversation::hermes_caller(&profile.argv, &session, title),
            "Hermes conversation mismatch"
        );
        Ok(run)
    }
    pub(crate) fn for_id(r: &crate::Registry, id: &str) -> Self {
        Self::for_run(r, id, std::env::var("PCTL_RUN_ID").ok().as_deref())
    }
    fn for_run(r: &crate::Registry, id: &str, expected: Option<&str>) -> Self {
        let run = r.runs.iter().find(|r| r.agent_id == id);
        let pids: Vec<i64> = r.runs.iter().filter_map(|r| r.pid.parse().ok()).collect();
        let caller = run
            .and_then(|run| run.pid.parse().ok())
            .and_then(|pid| crate::foreground::caller_of(pid, &pids));
        match caller {
            Some(crate::foreground::Caller::Session) => Actor::Agent { id: id.into() },
            Some(crate::foreground::Caller::Child(process)) => Actor::Child {
                id: id.into(),
                process,
            },
            Some(crate::foreground::Caller::Detached(process))
                if run.is_some_and(|r| expected == Some(r.id.as_str())) =>
            {
                Actor::Detached {
                    id: id.into(),
                    process,
                }
            }
            _ => Actor::Unbound { id: id.into() },
        }
    }
    pub(crate) fn run_id(&self, core: &Core) -> Result<String> {
        let Actor::Agent { id } = self else {
            bail!("session identity required")
        };
        let r = core.registry()?;
        if Self::has_hermes_identity(&r, id) {
            Ok(Self::hermes_caller(core, &r, id)?.id.clone())
        } else {
            Ok(std::env::var("PCTL_RUN_ID")?)
        }
    }
    pub(crate) fn require_bound(&self, core: &Core) -> Result<()> {
        if let Actor::Agent { id } = self
            && Self::has_hermes_identity(&core.registry()?, id)
        {
            Self::hermes_caller(core, &core.registry()?, id)
                .context("context_mismatch: Hermes caller no longer names the current session")?;
        }
        if let Actor::Unbound { id } = self {
            bail!(
                "context_mismatch: caller is not under the current run of claimed session {id}; use your own launcher context"
            );
        }
        Ok(())
    }
    /// The words `audit.jsonl` (`actor`) and `closed.jsonl` (`by`) keep.
    pub(crate) fn label(&self) -> String {
        match self {
            Actor::Person { device } => format!("person:{device}"),
            Actor::Agent { id } => format!("agent:{id}"),
            Actor::Child { id, process } => {
                format!("child:{id}:{}:{}", process.program, process.pid)
            }
            Actor::Detached { id, process } => {
                format!("detached:{id}:{}:{}", process.program, process.pid)
            }
            Actor::Unbound { id } => format!("unbound:{id}"),
            Actor::Shell | Actor::Unnamed => "shell".into(),
            Actor::Auto { rule } => format!("auto:{rule}"),
        }
    }
    /// The sender shown in the recipient's cell, never a child's parent's reply address.
    pub(crate) fn sender_name(&self, core: &Core) -> Option<String> {
        if let Actor::Child { id, process } = self {
            let r = core.registry().ok()?;
            let name = &r.agents.iter().find(|a| &a.id == id)?.name;
            return Some(format!(
                "{name} (child {}, pid {})",
                process.program, process.pid
            ));
        }
        if let Actor::Detached { id, process } = self {
            let r = core.registry().ok()?;
            let name = &r.agents.iter().find(|a| &a.id == id)?.name;
            return Some(format!(
                "{name} (detached {}, pid {})",
                process.program, process.pid
            ));
        }
        self.session_name(core)
    }
    pub(crate) fn require_session(&self, core: &Core) -> Result<()> {
        self.require_bound(core)?;
        if matches!(self, Actor::Detached { .. }) {
            bail!(
                "detached_process: {} is a detached helper, not the session itself",
                self.sender_name(core).unwrap_or_else(|| self.label())
            );
        }
        if let Actor::Child { process, .. } = self {
            bail!(
                "nested_harness: {} is a child, not the session itself; use a separate PCTL session for session commands and replies",
                self.sender_name(core)
                    .unwrap_or_else(|| format!("{} (pid {})", process.program, process.pid))
            );
        }
        Ok(())
    }
    fn policy_error(&self, core: &Core, reason: policy::Reason) -> anyhow::Error {
        if matches!(self, Actor::Child { .. } | Actor::Detached { .. }) {
            return anyhow!(
                "{} (caller: {})",
                reason.0,
                self.sender_name(core).unwrap_or_else(|| self.label())
            );
        }
        anyhow!(reason.0)
    }
    /// The name of the registered session an agent actor is.
    pub(crate) fn session_name(&self, core: &Core) -> Option<String> {
        let Actor::Agent { id } = self else {
            return None;
        };
        let r = core.registry().ok()?;
        r.agents
            .iter()
            .find(|a| &a.id == id)
            .map(|a| a.name.clone())
    }
    /// Every registered session has the same permissions. The legacy admin list is a no-op.
    pub(crate) fn admin(&self, core: &Core) -> Option<String> {
        self.session_name(core)
    }
    /// A session caller, including a shell in this server whose launcher marker was cleared.
    fn is_agent(&self, core: &Core) -> bool {
        match self {
            Actor::Agent { .. }
            | Actor::Child { .. }
            | Actor::Detached { .. }
            | Actor::Unbound { .. }
            | Actor::Unnamed => true,
            Actor::Shell => crate::app::agent_caller(core),
            Actor::Person { .. } | Actor::Auto { .. } => false,
        }
    }
    /// The app's rule (a person decided, so a run is stopped for them and a worktree is kept),
    /// against the CLI's rule (checks, and a worktree is trashed).
    fn decides_here(&self) -> bool {
        matches!(self, Actor::Person { .. } | Actor::Auto { .. })
    }
}

thread_local! {
    static ACTOR: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// The actor of the `do_action` running on this thread, for the log lines Core writes meanwhile.
pub(crate) fn current_actor() -> Option<String> {
    ACTOR.with_borrow(Clone::clone)
}

/// Sets the actor for the lines written until it drops.
pub(crate) struct Acting(Option<String>);

impl Acting {
    pub(crate) fn set(actor: &Actor) -> Self {
        Acting(ACTOR.with_borrow_mut(|a| a.replace(actor.label())))
    }
}

impl Acting {
    /// Names the CLI caller for the lines written meanwhile, unless a door already did. A call
    /// from inside a session's pane that carries no identity (`PCTL_AGENT_ID` unset or empty) is
    /// that session's, not a person's shell: it is recorded as `pane:SESSION`.
    pub(crate) fn caller_if_none(core: &Core) -> Option<Acting> {
        if current_actor().is_some() {
            return None;
        }
        let actor = Actor::from_env(core);
        let label = match &actor {
            Actor::Shell => {
                pane_session(core).map_or_else(|| actor.label(), |n| format!("pane:{n}"))
            }
            other => other.label(),
        };
        Some(Acting(ACTOR.with_borrow_mut(|a| a.replace(label))))
    }
}

/// The session whose pane this process runs under, when it does.
fn pane_session(core: &Core) -> Option<String> {
    let r = core.registry().ok()?;
    let me = std::process::id();
    r.runs.iter().find_map(|run| {
        let pane: u32 = run.pid.parse().ok()?;
        crate::tell::descendant_of(me, &[pane], crate::tell::parent_pid).then(|| {
            r.agents
                .iter()
                .find(|a| a.id == run.agent_id)
                .map(|a| a.name.clone())
        })?
    })
}

impl Drop for Acting {
    fn drop(&mut self) {
        ACTOR.with_borrow_mut(|a| *a = self.0.take());
    }
}

/// The pane and input kind the app saw, and its control connection when it has one.
#[derive(Clone)]
pub struct Via {
    pub pane: String,
    pub control: Option<Arc<crate::control::Control>>,
    pub typing: bool,
}

impl std::fmt::Debug for Via {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Via({})", self.pane)
    }
}

/// Everything that changes state; the session and input families so far.
#[derive(Clone, Debug)]
pub enum Action {
    SessionStart {
        /// A session name or an agent ID.
        target: String,
        new: bool,
        /// `agent start`: launch at once, with no conversation check and no settle wait; the
        /// answer is the run.
        immediate: bool,
    },
    SessionStop {
        /// A session name or an agent ID.
        target: String,
        /// The run the caller saw; the current one when absent.
        run: Option<String>,
    },
    SessionRestart {
        /// A session name or an agent ID.
        target: String,
        force: bool,
        new: bool,
        /// `agent restart`: the run to replace; it restarts at once, with no busy check, and the
        /// answer is the new run.
        run: Option<String>,
        immediate: bool,
    },
    /// Stop the run if any, then take the session off the list with a closed record.
    SessionEnd {
        name: String,
        note: Option<String>,
        outcome: Option<String>,
        /// The run the person saw (`Some("")`: none). A run that is not this one is refused, so
        /// an End never stops a run its person did not see. `None`: any.
        run: Option<String>,
    },
    SessionRemove {
        name: String,
    },
    /// Make a session its project's main, preserving a live main's handover.
    SetMain {
        /// A project ID or name.
        project: String,
        /// A session name or an agent ID.
        session: String,
    },
    ProjectOrder {
        project: Option<String>,
        up: bool,
        legacy: Vec<String>,
    },
    ProjectRename {
        /// A project ID or name.
        project: String,
        name: String,
    },
    /// Take a project off the registry; its folder and conversations are untouched.
    ProjectRemove {
        /// A project ID or name.
        project: String,
        /// The sessions the person was told end. A project that has others now is refused, so
        /// a remove never ends a session its person did not see. `None`: any.
        sessions: Option<Vec<String>>,
    },
    /// The folder new tabs and terminals start in; the person or any registered session may set it.
    ProjectRoot {
        /// A project ID or name.
        project: String,
        folder: std::path::PathBuf,
    },
    /// One line in a project's notes (`<root>/AGENTS.docs/notes.md`): the author is the calling session.
    Note {
        /// A project name or ID; the caller's own when absent.
        project: Option<String>,
        kind: String,
        line: String,
        /// The author as another computer's caller names it (`session@host`); else the calling session.
        by: Option<String>,
    },
    /// The person looked at a document: it is not new any more.
    DocRead {
        id: String,
    },
    /// Take documents off the lists: `key` is an ID or a path, `project` narrows a path.
    DocDone {
        key: String,
        project: Option<String>,
    },
    /// A question or comment about a document, or a saved one sent again.
    DocAsk {
        id: String,
        ask: Ask,
    },
    /// A document the app cannot draw (PDF, Office, a folder) opens in a reader program on the
    /// computer that holds it; `read: false` leaves it new (an agent asked, the person has not
    /// looked yet).
    DocOpen {
        id: String,
        read: bool,
    },
    /// End a document's reader session (`doc-<id>`): stop it and take it off the list. The
    /// document stays.
    DocClose {
        name: String,
    },
    /// A new name for a session; its agent ID stays, so layouts follow and `msg` takes the new name.
    SessionRename {
        /// A session name or an agent ID.
        target: String,
        name: String,
    },
    /// Press keys in a session's pane: `(literal, key)`, a literal being text to type as it is.
    Keys {
        /// A session name or an agent ID.
        target: String,
        /// The run the caller saw; the app's keys always name one.
        run: Option<String>,
        keys: Vec<(bool, String)>,
        /// The app's way to the pane (person only). Without it the keys go through the checks.
        via: Option<Via>,
        /// The phone's setting: it may type into a shell session.
        shell: bool,
        /// The dialog the phone showed, for a digit that answers it (`session::screen_dialog`).
        seen: Option<crate::session::Shown>,
    },
    /// Paste text into a session's pane.
    Paste {
        target: String,
        run: Option<String>,
        text: String,
        via: Option<Via>,
    },
    /// The literal Ctrl-C key; interruption is not asserted.
    Interrupt {
        target: String,
        run: String,
    },
    /// The Enter key alone into a terminal-line session (`input submit`).
    Submit {
        agent: String,
        run: String,
    },
    /// A controller agent stops its own child (`team stop`): the orchestration's checks and the
    /// stop under one hold of the registry lock.
    ChildStop {
        child: String,
    },
    /// A new project, its root a folder on the computer that holds it.
    ProjectAdd {
        name: String,
        root: std::path::PathBuf,
    },
}

impl Action {
    /// Exhaustive: a new action does not build until it names its kind, and then its policy row.
    pub fn kind(&self) -> ActionKind {
        match self {
            Action::SessionStart { .. } => ActionKind::SessionStart,
            Action::SessionStop { .. } => ActionKind::SessionStop,
            Action::SessionRestart { .. } => ActionKind::SessionRestart,
            Action::SessionEnd { .. } => ActionKind::SessionEnd,
            Action::SessionRemove { .. } => ActionKind::SessionRemove,
            Action::SetMain { .. } => ActionKind::SetMain,
            Action::ProjectOrder { .. } => ActionKind::ProjectOrder,
            Action::ProjectRename { .. } => ActionKind::ProjectRename,
            Action::ProjectRemove { .. } => ActionKind::ProjectRemove,
            Action::ProjectRoot { .. } => ActionKind::ProjectRoot,
            Action::Note { .. } => ActionKind::Note,
            Action::DocRead { .. } => ActionKind::DocRead,
            Action::DocDone { .. } => ActionKind::DocDone,
            Action::DocAsk { .. } => ActionKind::DocAsk,
            Action::DocOpen { .. } => ActionKind::DocOpen,
            Action::DocClose { .. } => ActionKind::DocClose,
            Action::SessionRename { .. } => ActionKind::SessionRename,
            Action::Keys { .. } => ActionKind::Keys,
            Action::Paste { .. } => ActionKind::Paste,
            Action::Interrupt { .. } => ActionKind::Interrupt,
            Action::Submit { .. } => ActionKind::Submit,
            Action::ChildStop { .. } => ActionKind::ChildStop,
            Action::ProjectAdd { .. } => ActionKind::ProjectAdd,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Ask {
    New(Box<mdv::threads::Event>),
    /// The saved question's request id.
    Retry(String),
}

/// What a door got back. `data` is what the CLI prints; `say` is for a person.
#[derive(Debug)]
pub struct Outcome {
    pub kind: Kind,
    pub say: String,
    pub code: Option<&'static str>,
    pub data: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Applied,
    Noop,
    Refused,
    Unknown,
}

impl Outcome {
    fn from(done: Result<Value>, say: String) -> Self {
        match done {
            Ok(data) => Outcome {
                kind: Kind::Applied,
                say,
                code: None,
                data,
            },
            Err(e) => {
                let say = format!("{e:#}");
                Outcome {
                    kind: Kind::Refused,
                    code: Some(crate::error_code(&say)),
                    say,
                    data: Value::Null,
                }
            }
        }
    }
    /// An input: `Ok(None)` is a run that changed, so nothing was touched.
    fn input(done: Result<Option<Value>>, say: String) -> Self {
        match done {
            Ok(Some(data)) => Outcome::from(Ok(data), say),
            Ok(None) => Outcome {
                kind: Kind::Noop,
                say: "changed: the pane no longer holds the run; nothing was touched".into(),
                code: None,
                data: Value::Null,
            },
            Err(e) => Outcome::from(Err(e), say),
        }
    }
    /// For a door that answers with `Result`: the data, or the refusal as the error it was.
    pub fn into_result(self) -> Result<Value> {
        match self.kind {
            Kind::Refused => Err(anyhow!(self.say)),
            _ => Ok(self.data),
        }
    }
}

/// The one entry point for a change.
pub fn do_action(core: &Core, actor: &Actor, action: Action) -> Outcome {
    if let Err(error) = actor.require_bound(core) {
        return Outcome::from(Err(error), String::new());
    }
    let _acting = Acting::set(actor);
    if matches!(actor, Actor::Child { .. } | Actor::Detached { .. })
        && policy::legacy_child_refused(action.kind())
    {
        return Outcome::from(
            actor.require_session(core).map(|()| Value::Null),
            String::new(),
        );
    }
    match action {
        Action::SessionStart {
            target,
            new,
            immediate,
        } => {
            let observed = run_state(core, &target);
            let request = StartSession {
                target: target.clone(),
                new,
                immediate,
            };
            let done =
                allowed_in(core, actor, request, observed).and_then(|p| start_session(core, p));
            Outcome::from(done, format!("Started {target}"))
        }
        Action::SessionStop { target, run } => {
            let request = StopSession {
                target: target.clone(),
                run,
            };
            let done = allowed(core, actor, request)
                .and_then(|p| stop_session(core, p))
                .map(|()| json!({"ok": true}));
            Outcome::from(done, format!("Stopped {target}"))
        }
        Action::SessionRestart {
            target,
            force,
            new,
            run,
            immediate,
        } => {
            let observed = run_state(core, &target);
            let request = RestartSession {
                target: target.clone(),
                force,
                new,
                run,
                immediate,
            };
            let done =
                allowed_in(core, actor, request, observed).and_then(|p| restart_session(core, p));
            let say = if matches!(done, Ok((_, true))) {
                "Started"
            } else {
                "Restarted"
            };
            Outcome::from(done.map(|(v, _)| v), format!("{say} {target}"))
        }
        Action::SessionEnd {
            name,
            note,
            outcome,
            run,
        } => {
            let project_id = core.registry().ok().and_then(|r| {
                let a = r.agents.iter().find(|a| a.name == name || a.id == name)?;
                Some(a.project_id.clone())
            });
            let said = if outcome.is_some() {
                Said::Outcome
            } else {
                Said::Nothing
            };
            let request = EndSession {
                name: name.clone(),
                note: note.clone(),
                outcome: outcome.clone(),
                run,
            };
            let mut decides = false;
            let mut stopped = false;
            let done = allowed_said(core, actor, request, said).and_then(|permit| {
                decides = permit.mode() == Mode::Decides;
                let (done, was_stopped) = end_session(core, permit);
                stopped = was_stopped;
                done
            });
            if let (Ok(_), Some(id), true) =
                (&done, &project_id, note.is_some() || outcome.is_some())
            {
                let how = outcome
                    .as_deref()
                    .map(|o| format!(" {o}"))
                    .unwrap_or_default();
                let why = note
                    .as_deref()
                    .map(|n| format!(": {n}"))
                    .unwrap_or_default();
                auto_note(
                    core,
                    actor,
                    id,
                    "result",
                    &format!("{name} closed{how}{why}"),
                );
            }
            let say = match (decides, stopped) {
                (false, _) => format!("Ended {name}"),
                (true, true) => format!("Ended {name} (conversation kept)"),
                (true, false) => format!("Removed {name} from the list (conversation kept)"),
            };
            let say = match done
                .as_ref()
                .ok()
                .and_then(|v| v["project_notice"].as_str())
            {
                Some(notice) => format!("{say}\n{notice}"),
                None => say,
            };
            Outcome::from(done, say)
        }
        Action::SessionRemove { name } => {
            let observed = run_state(core, &name);
            let done = allowed_in(core, actor, RemoveSession(name.clone()), observed)
                .and_then(|p| remove_session(core, p));
            Outcome::from(done, format!("Removed {name}"))
        }
        Action::SetMain { project, session } => {
            let done = (|| {
                let r = core.registry()?;
                let projects: Vec<_> = r
                    .projects
                    .iter()
                    .filter(|p| p.id == project || p.name == project)
                    .collect();
                let handing_over = match (actor, projects.as_slice()) {
                    (Actor::Agent { id }, [p]) => r
                        .project_main(&p.id)
                        .ok()
                        .flatten()
                        .is_some_and(|main| main.id == *id),
                    _ => false,
                };
                ensure!(
                    projects.len() == 1,
                    "project missing or ambiguous; use its ID"
                );
                let agents: Vec<_> = r
                    .agents
                    .iter()
                    .filter(|a| a.id == session || a.name == session)
                    .collect();
                ensure!(
                    agents.len() == 1,
                    "session missing or ambiguous; use its ID"
                );
                let change = match (handing_over, actor) {
                    (true, Actor::Agent { id }) => crate::project_main::Change::Handover(id),
                    _ if actor.is_agent(core) => crate::project_main::Change::Vacant,
                    _ => crate::project_main::Change::Person,
                };
                let done = core.set_project_main(&projects[0].id, &agents[0].id, change)?;
                if handing_over && done["changed"] == false {
                    return Ok(done);
                }
                core.layout_auto_all();
                let mut line = format!("main of {} is now {}", projects[0].name, agents[0].name);
                if handing_over && let Some(name) = actor.session_name(core) {
                    line.push_str(&format!(" (handed over by {name})"));
                }
                auto_note(core, actor, &projects[0].id, "fact", &line);
                Ok(done)
            })();
            Outcome::from(done, format!("Project main: {session}"))
        }
        Action::ProjectOrder {
            project,
            up,
            legacy,
        } => Outcome::from(
            allowed(
                core,
                actor,
                OrderProjects {
                    project,
                    up,
                    legacy,
                },
            )
            .and_then(|p| {
                let r = p.into_payload();
                core.order_project(r.project.as_deref(), r.up, &r.legacy)
            }),
            "Project order saved".into(),
        ),
        Action::ProjectRoot { project, folder } => {
            let done = (|| {
                use crate::poh::projects::{RootCaller, root_as};
                let caller = match actor {
                    Actor::Agent { .. } => RootCaller::Agent(
                        actor
                            .session_name(core)
                            .context("root change requires a registered session")?,
                    ),
                    Actor::Person { .. } | Actor::Shell | Actor::Auto { .. } => {
                        RootCaller::Person(actor.label())
                    }
                    _ => anyhow::bail!(
                        "root change requires the person or a registered agent session"
                    ),
                };
                root_as(&project, &folder, caller, || {
                    core.set_project_root(&project, &folder).map(|_| ())
                })
            })();
            if done.is_ok()
                && let Ok(id) = core.resolve_project(&project)
            {
                let line = format!("root of {project} is now {}", folder.display());
                auto_note(core, actor, &id, "fact", &line);
            }
            Outcome::from(done, format!("Root of {project}: {}", folder.display()))
        }
        Action::Note {
            project,
            kind,
            line,
            by: named,
        } => {
            let done = (|| {
                let r = core.registry()?;
                let p = crate::notes::project(&r, project.as_deref())?;
                let by = actor.sender_name(core);
                let by = named.or(by);
                crate::notes::add(&core.state, &p, &kind, &line, by.as_deref(), crate::now())
            })();
            Outcome::from(done, "Noted".to_string())
        }
        Action::Submit { agent, run } => {
            let done = core
                .submit_line(&agent, &run)
                .map(|()| json!({"ok":true,"result":"enter_key_delivered; acceptance unverified"}));
            Outcome::from(done, format!("Enter into {agent}"))
        }
        Action::ChildStop { child } => {
            let done = (|| {
                let mut held = crate::orchestration::child_stop_checked(core, &child)?;
                let stopped = core.terminate_locked(&mut held.r, &held.run.agent_id, &held.run.id);
                crate::orchestration::child_stopped(core, &held, stopped)
            })();
            Outcome::from(done, format!("Stopped child {child}"))
        }
        Action::ProjectAdd { name, root } => {
            let done = core
                .register_project(&name, &root)
                .and_then(|p| Ok(serde_json::to_value(p)?));
            Outcome::from(done, format!("Added project {name}"))
        }
        Action::DocRead { id } => {
            let done = allowed(core, actor, ReadDoc(id)).and_then(|p| read_doc(core, p));
            Outcome::from(done, "Marked read".into())
        }
        Action::DocDone { key, project } => {
            let done = allowed(core, actor, RetireDocs { key, project })
                .and_then(|p| retire_docs(core, p));
            Outcome::from(done, "Removed from the list".into())
        }
        Action::DocAsk { id, ask } => {
            let done =
                allowed(core, actor, AskDoc { id, ask }).and_then(|p| ask_about_doc(core, p));
            Outcome::from(done.map(|state| json!({"state": state})), "Asked".into())
        }
        Action::DocOpen { id, read } => {
            let done = allowed(
                core,
                actor,
                OpenDoc {
                    id: id.clone(),
                    read,
                },
            )
            .and_then(|p| {
                if read {
                    allowed(core, actor, ReadDoc(id.clone()))?;
                }
                open_doc(core, p)
            });
            Outcome::from(
                done.map(|name| json!({"name": name})),
                format!("Opened {id}"),
            )
        }
        Action::DocClose { name } => {
            let done = allowed(core, actor, CloseReader(name.clone()))
                .and_then(|p| close_doc_reader(core, p))
                .map(|()| json!({}));
            Outcome::from(done, format!("Closed {name}"))
        }
        Action::ProjectRename { project, name } => {
            let done = core
                .resolve_project(&project)
                .and_then(|id| core.rename_project(&id, &name))
                .map(|()| json!({"ok": true}));
            Outcome::from(done, format!("Renamed {project} to {name}"))
        }
        Action::ProjectRemove { project, sessions } => {
            let (mut ended, mut retired) = (0, 0);
            let mut done = || {
                if !actor.decides_here() {
                    // An agent or a shell removes only an empty project.
                    return core.remove_project(&project);
                }
                // A person decided: its sessions end as End does (conversations and worktrees
                // kept) and its documents leave the lists; the files are untouched.
                let id = core.resolve_project(&project)?;
                let r = core.registry()?;
                let names: Vec<String> = r
                    .agents
                    .iter()
                    .filter(|a| a.project_id == id)
                    .map(|a| a.name.clone())
                    .collect();
                let name = r
                    .projects
                    .iter()
                    .find(|p| p.id == id)
                    .map(|p| p.name.clone())
                    .unwrap_or_default();
                drop(r);
                if let Some(seen) = &sessions {
                    let (mut a, mut b) = (seen.clone(), names.clone());
                    a.sort();
                    b.sort();
                    ensure!(a == b, "sessions changed since you asked; ask again");
                }
                for name in names {
                    let end = Action::SessionEnd {
                        name,
                        note: None,
                        outcome: None,
                        run: None,
                    };
                    do_action(core, actor, end).into_result()?;
                    ended += 1;
                }
                for d in core.project_listed_documents(&name)? {
                    core.doc_done(&d.id, Some(&id), None)?;
                    retired += 1;
                }
                core.remove_project(&id)
            };
            let done = done();
            let say = format!(
                "Removed project {project}: {ended} sessions ended, {retired} documents left the lists; conversations and the folder kept"
            );
            Outcome::from(done, say)
        }
        Action::SessionRename { target, name } => {
            let request = RenameSession {
                target: target.clone(),
                name: name.clone(),
            };
            let done = allowed(core, actor, request).and_then(|p| rename_session(core, p));
            let mut say = format!("Renamed {target} to {name}");
            if let Ok(data) = &done {
                let status = &data["harness_name"];
                say.push_str(&format!(
                    "; harness name: {}",
                    status["result"].as_str().unwrap_or("unknown")
                ));
                if let Some(reason) = status["reason"].as_str() {
                    say.push_str(&format!(" ({reason})"));
                }
            }
            Outcome::from(done, say)
        }
        Action::Keys {
            target,
            run,
            keys,
            via,
            shell,
            seen,
        } => {
            let done = type_into(
                core,
                actor,
                &target,
                run.as_deref(),
                &keys,
                via,
                shell,
                seen.as_ref(),
            );
            Outcome::input(done, format!("Typed into {target}"))
        }
        Action::Paste {
            target,
            run,
            text,
            via,
        } => {
            let done = paste_into(core, actor, &target, run.as_deref(), &text, via);
            Outcome::input(done, format!("Pasted into {target}"))
        }
        Action::Interrupt { target, run } => {
            let done = (|| {
                let id = match resolve(core, &target) {
                    Ok((_, id)) => id,
                    // An ID that names no session reaches `send_ctrl_c` as it is, as it always did.
                    Err(_) => target.clone(),
                };
                core.send_ctrl_c(&id, &run)?;
                Ok(Some(json!({"ok": true})))
            })();
            Outcome::input(done, format!("Sent Ctrl-C to {target}"))
        }
    }
}

/// Who the keys of a door may press. A person's app types anything, text included, over its own
/// way to the pane; an agent, the shell and the phone press named keys, through the checks (the
/// allowed list, the suggestion check, a blocked dialog the phone answers only by the dialog it
/// saw). Text is for
/// `pctl session prompt` and `msg`.
#[allow(clippy::too_many_arguments)]
fn type_into(
    core: &Core,
    actor: &Actor,
    target: &str,
    run: Option<&str>,
    keys: &[(bool, String)],
    via: Option<Via>,
    shell: bool,
    seen: Option<&crate::session::Shown>,
) -> Result<Option<Value>> {
    if let (Actor::Person { .. }, Some(via)) = (actor, via) {
        let run = run.context("a person's keys name the run they saw")?;
        let typed = crate::bridge::type_keys(core, via.control, &via.pane, run, keys, via.typing)?
            .sent()?;
        if typed {
            audit_burst(core, run, "keys");
        }
        return Ok(typed.then(|| json!({})));
    }
    let named = keys
        .iter()
        .map(|(literal, key)| {
            ensure!(
                !literal,
                "unsupported: text is not a key; send text with pctl session prompt or msg"
            );
            Ok(key.clone())
        })
        .collect::<Result<Vec<_>>>()?;
    let phone = matches!(actor, Actor::Person { device } if device.starts_with("phone"));
    let (name, _) = resolve(core, target)?;
    core.session_keys_checked(&name, &named, phone.then_some(shell), seen)
        .map(Some)
}

/// Paste: a person's app pastes any text as one bracketed paste; an agent or the shell pastes one
/// printable line, with the checks.
fn paste_into(
    core: &Core,
    actor: &Actor,
    target: &str,
    run: Option<&str>,
    text: &str,
    via: Option<Via>,
) -> Result<Option<Value>> {
    if let (Actor::Person { .. }, Some(via)) = (actor, via) {
        let run = run.context("a person's paste names the run they saw")?;
        let pasted = crate::bridge::paste_text(core, &via.pane, run, text)?.sent()?;
        if pasted {
            audit_burst(core, run, "paste");
        }
        return Ok(pasted.then(|| json!({})));
    }
    let run = run.context("expected-run required")?;
    let id = resolve(core, target).map_or_else(|_| target.to_string(), |(_, id)| id);
    core.paste_line(&id, run, text)?;
    Ok(Some(json!({"ok": true})))
}

/// The app types without a line of audit per key: one line when a run gets input after ten quiet
/// seconds. Written after the keys are typed, so the audit never delays a key.
fn audit_burst(core: &Core, run: &str, what: &str) {
    static LAST: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
    const QUIET: Duration = Duration::from_secs(10);
    let due = {
        let Ok(mut last) = LAST.lock() else { return };
        let seen = last.get_or_insert_with(HashMap::new);
        let now = Instant::now();
        let due = seen
            .get(run)
            .is_none_or(|t| now.duration_since(*t) >= QUIET);
        if due {
            if seen.len() > 64 {
                seen.retain(|_, t| now.duration_since(*t) < QUIET);
            }
            seen.insert(run.to_string(), now);
        }
        due
    };
    if due {
        let _ = core.audit(what, run, "typing; one line for a burst of input");
    }
}

/// Held while a reader program is looked for and started.
fn open_lock(core: &Core) -> Result<std::fs::File> {
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(core.state.join("doc-open.lock"))?;
    fs2::FileExt::lock_exclusive(&f)?;
    Ok(f)
}

/// Stop a document's reader session and take it off the list.
pub(crate) fn close_reader(core: &Core, name: &str) -> Result<()> {
    let s = core.session_get(name)?;
    ensure!(s["viewer"] == true, "{name} is not a document reader");
    if let (Some(agent), Some(run)) = (s["agent_id"].as_str(), s["run_id"].as_str()) {
        core.terminate(agent, run)?;
    }
    core.session_remove(name).map(drop)
}

/// The name and agent ID of a session named by either.
fn resolve(core: &Core, target: &str) -> Result<(String, String)> {
    let r = core.registry()?;
    let a = match core.by_name(&r, target) {
        Ok(a) => a,
        Err(e) => r.agents.iter().find(|a| a.id == target).ok_or(e)?,
    };
    Ok((a.name.clone(), a.id.clone()))
}

/// Stop a session's run, the one named by `seen` when it is given. A session without a run has
/// nothing to stop; one whose run is not `seen` is refused. True when a run was stopped.
fn stop_seen(core: &Core, name: &str, seen: Option<&str>) -> Result<bool> {
    let s = core.session_get(name)?;
    let run = s["run_id"].as_str().unwrap_or_default();
    if let Some(seen) = seen.filter(|x| *x != run) {
        if seen.is_empty() {
            bail!("{name} started again; not closed");
        }
        bail!("{name} has a new run since you asked; ask again");
    }
    if run.is_empty() {
        return Ok(false);
    }
    core.terminate(s["agent_id"].as_str().unwrap_or_default(), run)?;
    Ok(true)
}

/// Stop `run` of a session (its current one when absent). An ID that names no session is handed
/// to `terminate` as it is when the run is given, as `agent terminate` always did.
fn stop(core: &Core, target: &str, run: Option<&str>) -> Result<()> {
    match (resolve(core, target), run) {
        (Ok((name, id)), run) => {
            let current = core.session_get(&name)?;
            let run = run.or(current["run_id"].as_str()).unwrap_or_default();
            core.terminate(&id, run)
        }
        (Err(_), Some(run)) => core.terminate(target, run),
        (Err(e), None) => Err(e),
    }
}

/// End the dead run the rule was decided on (`Mode::EndDeadRunFirst`): a person's door ends a run whose
/// program quit, so the session can be started again or removed like a stopped one. A CLI caller must
/// `agent terminate` it itself: an exit is not completion, and start and remove refuse a run that
/// exists. The run is the one the rule saw, so a replacement run is refused (`stale_run`), not ended.
fn end_seen_run(core: &Core, seen: &Seen) -> Result<()> {
    if let (Some(agent), Some(run)) = (&seen.agent, &seen.run) {
        core.terminate(agent, run)?;
    }
    Ok(())
}

/// The state of the run of the session a request names, and which session and run that was.
fn run_state(core: &Core, target: &str) -> (Run, Seen) {
    let none = (Run::Na, Seen::default());
    let Ok((name, _)) = resolve(core, target) else {
        return none;
    };
    let Ok(s) = core.session_get(&name) else {
        return none;
    };
    let seen = Seen {
        agent: s["agent_id"].as_str().map(String::from),
        run: s["run_id"]
            .as_str()
            .filter(|r| !r.is_empty())
            .map(String::from),
    };
    let run = if seen.run.is_none() {
        Run::None
    } else if s["status"] == "exited" {
        Run::Dead
    } else {
        Run::Live
    };
    (run, seen)
}

struct OrderProjects {
    project: Option<String>,
    up: bool,
    legacy: Vec<String>,
}
impl Request for OrderProjects {
    const KIND: ActionKind = ActionKind::ProjectOrder;
}
/// What each session mechanism is asked to do (like the document ones below: one type per action).
pub struct StartSession {
    pub target: String,
    pub new: bool,
    pub immediate: bool,
}
pub struct StopSession {
    pub target: String,
    pub run: Option<String>,
}
pub struct RestartSession {
    pub target: String,
    pub force: bool,
    pub new: bool,
    pub run: Option<String>,
    pub immediate: bool,
}
pub struct EndSession {
    pub name: String,
    pub note: Option<String>,
    pub outcome: Option<String>,
    /// The run the person saw (`Some("")`: none); any when absent.
    pub run: Option<String>,
}
pub struct RemoveSession(pub String);
pub struct RenameSession {
    pub target: String,
    pub name: String,
}
impl Request for StartSession {
    const KIND: ActionKind = ActionKind::SessionStart;
}
impl Request for StopSession {
    const KIND: ActionKind = ActionKind::SessionStop;
}
impl Request for RestartSession {
    const KIND: ActionKind = ActionKind::SessionRestart;
}
impl Request for EndSession {
    const KIND: ActionKind = ActionKind::SessionEnd;
}
impl Request for RemoveSession {
    const KIND: ActionKind = ActionKind::SessionRemove;
}
impl Request for RenameSession {
    const KIND: ActionKind = ActionKind::SessionRename;
}

/// The operation lock of the session a request names (see `Core::op_lock`), held by the action's
/// mechanism from its first check to its last step.
fn session_op(core: &Core, target: &str) -> Result<Option<crate::OpGuard>> {
    resolve(core, target)
        .ok()
        .map(|(_, id)| core.op_lock(&id))
        .transpose()
}

fn start_session(core: &Core, permit: Permit<StartSession>) -> Result<Value> {
    let (mode, seen) = (permit.mode(), permit.seen().clone());
    let StartSession {
        target,
        new,
        immediate,
    } = permit.into_payload();
    let _op = session_op(core, &target)?;
    let (name, id) = match resolve(core, &target) {
        Ok(found) => found,
        // An ID that names no session reaches `start` as it is, as `agent start` always did.
        Err(_) if immediate => return Ok(serde_json::to_value(core.start(&target)?)?),
        Err(e) => return Err(e),
    };
    if mode == Mode::EndDeadRunFirst {
        end_seen_run(core, &seen)?;
    }
    if immediate {
        Ok(serde_json::to_value(core.start(&id)?)?)
    } else {
        core.session_start_seen(&name, new, &seen)
    }
}

fn stop_session(core: &Core, permit: Permit<StopSession>) -> Result<()> {
    let StopSession { target, run } = permit.into_payload();
    let _op = session_op(core, &target)?;
    stop(core, &target, run.as_deref())
}

/// The answer, and whether the session was started instead of restarted.
fn restart_session(core: &Core, permit: Permit<RestartSession>) -> Result<(Value, bool)> {
    let (mode, seen) = (permit.mode(), permit.seen().clone());
    let RestartSession {
        target,
        force,
        new,
        run,
        immediate,
    } = permit.into_payload();
    let _op = session_op(core, &target)?;
    match (resolve(core, &target), immediate) {
        (Ok((_, id)), true) => Ok((
            serde_json::to_value(core.restart(&id, run.as_deref().unwrap_or_default(), force)?)?,
            false,
        )),
        // An ID that names no session reaches `restart` as it is, as `agent restart` always did.
        (Err(_), true) => Ok((
            serde_json::to_value(core.restart(
                &target,
                run.as_deref().unwrap_or_default(),
                force,
            )?)?,
            false,
        )),
        (resolved, false) => {
            let name = resolved?.0;
            // A run that ended (`/exit`, a stop) leaves no run to restart: the session is started
            // again in its conversation, as `session start` does.
            if mode == Mode::StartInstead {
                core.session_start_seen(&name, new, &seen)
                    .map(|v| (v, true))
            } else {
                core.session_restart_seen(&name, force, new, &seen)
                    .map(|v| (v, false))
            }
        }
    }
}

/// The answer, and whether a run was stopped. A person's door (`Mode::Decides`) stops the run it saw
/// and keeps the worktree; a registered session closes across projects with an outcome.
/// Every close holds the session's operation lock.
fn end_session(core: &Core, permit: Permit<EndSession>) -> (Result<Value>, bool) {
    let (mode, agent) = (permit.mode(), permit.agent().map(String::from));
    let EndSession {
        name,
        note,
        outcome,
        run,
    } = permit.into_payload();
    let decides = mode == Mode::Decides;
    let mut stopped = false;
    let done = (|| {
        let _op = session_op(core, &name)?;
        if decides {
            stopped = stop_seen(core, &name, run.as_deref())?;
        }
        let closer = match (mode, agent.as_deref()) {
            (Mode::OwnProject, Some(id)) => Closer::Session(id),
            (Mode::AnyProject, Some(id)) => Closer::Session(id),
            _ => Closer::Person,
        };
        core.session_close_with(&name, note.as_deref(), outcome.as_deref(), decides, closer)
    })();
    (done, stopped)
}

fn remove_session(core: &Core, permit: Permit<RemoveSession>) -> Result<Value> {
    let (mode, seen) = (permit.mode(), permit.seen().clone());
    let name = permit.into_payload().0;
    let _op = session_op(core, &name)?;
    if mode == Mode::EndDeadRunFirst {
        end_seen_run(core, &seen)?;
    }
    core.session_remove_seen(&name, seen.agent.as_deref())
}

fn rename_session(core: &Core, permit: Permit<RenameSession>) -> Result<Value> {
    let RenameSession { target, name } = permit.into_payload();
    let _op = session_op(core, &target)?;
    let (old, id) = resolve(core, &target)?;
    rename_session_observed(core, &old, &id, &name)
}

/// What each document mechanism is asked to do: one type per action, so a `Permit` made for one
/// cannot be taken by another's mechanism.
///
/// A permit made for closing a reader does not run the read mechanism:
///
/// ```compile_fail,E0308
/// use pctl::{action::{CloseReader, ReadDoc}, policy::{Caller, Facts, Permit, Seen, Who, decide}};
/// fn read(_: Permit<ReadDoc>) {}
/// let who = Who { caller: Caller::App, label: String::new(), agent: None, project: None };
/// let closing = decide(&who, &Facts::of(Caller::App), Seen::default(), CloseReader("x".into())).unwrap();
/// read(closing);
/// ```
pub struct ReadDoc(pub String);
pub struct RetireDocs {
    pub key: String,
    pub project: Option<String>,
}
pub struct AskDoc {
    pub id: String,
    pub ask: Ask,
}
pub struct OpenDoc {
    pub id: String,
    pub read: bool,
}
pub struct CloseReader(pub String);

impl Request for ReadDoc {
    const KIND: ActionKind = ActionKind::DocRead;
}
impl Request for RetireDocs {
    const KIND: ActionKind = ActionKind::DocDone;
}
impl Request for AskDoc {
    const KIND: ActionKind = ActionKind::DocAsk;
}
impl Request for OpenDoc {
    const KIND: ActionKind = ActionKind::DocOpen;
}
impl Request for CloseReader {
    const KIND: ActionKind = ActionKind::DocClose;
}

/// Ask the policy table (`policy.rs`) whether this caller may make this request. A refusal is the
/// table's words, as the door has always printed them; an allowance is a `Permit` that carries the
/// request, and the mechanism below takes only that. The caller is read here, once.
fn allowed<R: Request>(core: &Core, actor: &Actor, request: R) -> Result<Permit<R>> {
    let who = Who::from_actor(core, actor);
    policy::decide(&who, &Facts::of(who.caller), Seen::default(), request)
        .map_err(|r| actor.policy_error(core, r))
}

/// `allowed` for a rule that looks at what the request said (an outcome).
fn allowed_said<R: Request>(
    core: &Core,
    actor: &Actor,
    request: R,
    said: Said,
) -> Result<Permit<R>> {
    let who = Who::from_actor(core, actor);
    let facts = Facts {
        said,
        ..Facts::of(who.caller)
    };
    policy::decide(&who, &facts, Seen::default(), request).map_err(|r| actor.policy_error(core, r))
}

/// `allowed` for a rule that depends on the state of a run: what `run_state` saw goes into the
/// permit.
fn allowed_in<R: Request>(
    core: &Core,
    actor: &Actor,
    request: R,
    (run, seen): (Run, Seen),
) -> Result<Permit<R>> {
    let who = Who::from_actor(core, actor);
    let facts = Facts {
        run,
        ..Facts::of(who.caller)
    };
    policy::decide(&who, &facts, seen, request).map_err(|r| actor.policy_error(core, r))
}

fn read_doc(core: &Core, permit: Permit<ReadDoc>) -> Result<Value> {
    core.doc_read(&permit.payload().0)
}

/// A scoped document permit binds its project to the observation; current sessions use Plain.
/// With `Mode::OwnProject`, the project the
/// permit carries, and, with the lock held, read again from the session's id.
fn retire_docs(core: &Core, permit: Permit<RetireDocs>) -> Result<Value> {
    let (mode, scope, agent) = (
        permit.mode(),
        permit.scope().map(String::from),
        permit.agent().map(String::from),
    );
    let own = match (mode, scope.as_deref()) {
        // A session that is no longer registered is not a person: it retires nothing.
        (Mode::OwnProject, None) => {
            bail!("ownership_denied: your session is not registered; it retires no documents")
        }
        (_, scope) => scope,
    };
    let RetireDocs { key, project } = permit.into_payload();
    core.doc_done_checked(&key, project.as_deref(), own, || {
        mode != Mode::OwnProject
            || agent
                .as_deref()
                .and_then(|a| policy::project_of(core, a))
                .as_deref()
                == own
    })
    .map(|gone| json!(gone))
}

fn ask_about_doc(core: &Core, permit: Permit<AskDoc>) -> Result<String> {
    let AskDoc { id, ask } = permit.into_payload();
    let mut hook = crate::view::ask_hook(core);
    match ask {
        Ask::New(event) => core.doc_ask(&id, *event, &mut hook),
        Ask::Retry(req) => core.doc_retry(&id, &req, &mut hook),
    }
}

/// Two apps opening one document at once: the second waits here and finds the first's reader (the
/// name is the reader), instead of registering another of that name.
fn open_doc(core: &Core, permit: Permit<OpenDoc>) -> Result<String> {
    let OpenDoc { id, read } = permit.into_payload();
    let _lock = open_lock(core)?;
    core.doc_open_as(&id, read)
}

fn close_doc_reader(core: &Core, permit: Permit<CloseReader>) -> Result<()> {
    close_reader(core, &permit.payload().0)
}

/// The actions as plain kinds, to list them and to say where each can be reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionKind {
    SessionStart,
    SessionStop,
    SessionRestart,
    SessionEnd,
    SessionRemove,
    SetMain,
    ProjectOrder,
    ProjectRename,
    ProjectRemove,
    SessionRename,
    ProjectRoot,
    Note,
    Keys,
    Paste,
    Interrupt,
    DocRead,
    DocDone,
    DocAsk,
    DocOpen,
    DocClose,
    Submit,
    ChildStop,
    ProjectAdd,
}

impl ActionKind {
    pub const ALL: [ActionKind; 23] = [
        ActionKind::SessionStart,
        ActionKind::SessionStop,
        ActionKind::SessionRestart,
        ActionKind::SessionEnd,
        ActionKind::SessionRemove,
        ActionKind::SetMain,
        ActionKind::ProjectOrder,
        ActionKind::ProjectRename,
        ActionKind::ProjectRemove,
        ActionKind::SessionRename,
        ActionKind::ProjectRoot,
        ActionKind::Note,
        ActionKind::Keys,
        ActionKind::Paste,
        ActionKind::Interrupt,
        ActionKind::DocRead,
        ActionKind::DocDone,
        ActionKind::DocAsk,
        ActionKind::DocOpen,
        ActionKind::DocClose,
        ActionKind::Submit,
        ActionKind::ChildStop,
        ActionKind::ProjectAdd,
    ];
    /// The tag tests carry: `doors: <tag> cli|app|phone|seam`.
    pub fn tag(self) -> &'static str {
        match self {
            ActionKind::SessionStart => "session-start",
            ActionKind::SessionStop => "session-stop",
            ActionKind::SessionRestart => "session-restart",
            ActionKind::SessionEnd => "session-end",
            ActionKind::SessionRemove => "session-remove",
            ActionKind::SetMain => "set-main",
            ActionKind::ProjectOrder => "project-order",
            ActionKind::ProjectRename => "project-rename",
            ActionKind::ProjectRemove => "project-remove",
            ActionKind::SessionRename => "session-rename",
            ActionKind::ProjectRoot => "project-root",
            ActionKind::Note => "note",
            ActionKind::Keys => "keys",
            ActionKind::Paste => "paste",
            ActionKind::Interrupt => "interrupt",
            ActionKind::DocRead => "doc-read",
            ActionKind::DocDone => "doc-done",
            ActionKind::DocAsk => "doc-ask",
            ActionKind::DocOpen => "doc-open",
            ActionKind::DocClose => "doc-close",
            ActionKind::Submit => "submit",
            ActionKind::ChildStop => "child-stop",
            ActionKind::ProjectAdd => "project-add",
        }
    }
}

/// How one door reaches an action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Door {
    /// It exists: the command or the menu entry.
    At(&'static str),
    /// Decided, not built yet: the endpoint it will have. The test for it comes with the endpoint.
    Planned(&'static str),
    /// There is none, and this is why.
    Not(&'static str),
}

#[derive(Clone, Copy, Debug)]
pub struct Doors {
    pub cli: Door,
    pub app: Door,
    pub phone: Door,
}

/// Where each action can be reached. Exhaustive: a new action without its doors does not build.
pub fn doors(kind: ActionKind) -> Doors {
    match kind {
        ActionKind::SessionStart => Doors {
            cli: Door::At("session start"),
            app: Door::At("Start"),
            phone: Door::At("POST /api/session-start"),
        },
        ActionKind::SessionStop => Doors {
            cli: Door::At("agent terminate"),
            app: Door::At("Stop"),
            phone: Door::At("POST /api/session-stop"),
        },
        ActionKind::SessionRestart => Doors {
            cli: Door::At("session restart"),
            app: Door::At("Restart"),
            phone: Door::At("POST /api/session-restart"),
        },
        ActionKind::SessionEnd => Doors {
            cli: Door::At("session close"),
            app: Door::At("End session…"),
            phone: Door::At("POST /api/session-end"),
        },
        ActionKind::SessionRemove => Doors {
            cli: Door::At("session remove"),
            app: Door::At("Remove"),
            phone: Door::At("POST /api/session-remove"),
        },
        ActionKind::SetMain => Doors {
            cli: Door::At("project main"),
            app: Door::At("Set as project main"),
            phone: Door::At("POST /api/project-main"),
        },
        ActionKind::ProjectOrder => Doors {
            cli: Door::Not("presentation: agents observe project list; people arrange it"),
            app: Door::At("Move up / Move down"),
            phone: Door::Not("reads the owner order through POST /api/projects"),
        },
        ActionKind::ProjectRename => Doors {
            cli: Door::At("project rename"),
            app: Door::At("Rename project…"),
            phone: Door::Not("decided 2026-10-22: the phone gets the session operations only"),
        },
        ActionKind::ProjectRemove => Doors {
            cli: Door::At("project remove"),
            app: Door::At("Remove project…"),
            phone: Door::Not("decided 2026-10-22: the phone gets the session operations only"),
        },
        ActionKind::SessionRename => Doors {
            cli: Door::At("session rename"),
            app: Door::At("Rename…"),
            phone: Door::Not("decided 2026-10-22: the phone gets the session operations only"),
        },
        ActionKind::Note => Doors {
            cli: Door::At("note"),
            app: Door::Not(
                "read-only: the Memory view shows a project's notes; an agent writes them",
            ),
            phone: Door::Not("read-only: the phone reads a project's notes; an agent writes them"),
        },
        ActionKind::ProjectRoot => Doors {
            cli: Door::At("project root"),
            app: Door::At("Reconnect root…"),
            phone: Door::Not("decided 2026-10-22: the phone gets the session operations only"),
        },
        ActionKind::Keys => Doors {
            cli: Door::At("session keys"),
            app: Door::At("typing in a cell"),
            phone: Door::At("POST /api/keys"),
        },
        ActionKind::Paste => Doors {
            cli: Door::At("input paste"),
            app: Door::At("paste into a cell"),
            phone: Door::Not(
                "the phone sends a line of words with /api/prompt, not a terminal paste",
            ),
        },
        ActionKind::Interrupt => Doors {
            cli: Door::At("agent interrupt"),
            app: Door::Not("a person's Ctrl-C is a key typed in the cell (Keys)"),
            phone: Door::Not("the phone's Ctrl-C is a key pressed with /api/keys (Keys)"),
        },
        ActionKind::DocRead => Doors {
            cli: Door::At("show"),
            app: Door::At("opening a document"),
            phone: Door::At("POST /api/document-read"),
        },
        ActionKind::DocDone => Doors {
            cli: Door::At("show"),
            app: Door::At("Done (remove from list)"),
            phone: Door::At("POST /api/document-done"),
        },
        ActionKind::DocAsk => Doors {
            cli: Door::Not(
                "an agent answers questions (`show --answer`); asking is the person's, in a reader",
            ),
            app: Door::At("Ask about a paragraph"),
            phone: Door::Not(
                "the phone reads documents; questions are asked in the app or `pctl view`",
            ),
        },
        ActionKind::DocOpen => Doors {
            cli: Door::Not(
                "`pctl view` runs a reader in the person's own terminal; it starts no session",
            ),
            app: Door::At("opening a PDF or Office file"),
            phone: Door::Not("the phone shows a document in its page; it starts no reader program"),
        },
        ActionKind::DocClose => Doors {
            cli: Door::Not("a reader session ends with `session close`, like any session"),
            app: Door::At("Close (the document stays)"),
            phone: Door::Not("the phone reads documents in the page; it starts no reader program"),
        },
        ActionKind::Submit => Doors {
            cli: Door::At("input submit"),
            app: Door::Not("a person's Enter is a key typed in the cell (Keys)"),
            phone: Door::Not("the phone's Enter is a key (/api/keys) or the end of /api/prompt"),
        },
        ActionKind::ChildStop => Doors {
            cli: Door::At("team stop"),
            app: Door::Not(
                "children are a controller agent's; a person stops any session with Stop",
            ),
            phone: Door::Not(
                "children are a controller agent's; the phone stops a session with Stop",
            ),
        },
        ActionKind::ProjectAdd => Doors {
            cli: Door::At("project add"),
            app: Door::At("[+] in the sidebar"),
            phone: Door::Not(
                "a project's folder is picked where the folders are: the app or the CLI",
            ),
        },
    }
}

/// A line PCTL writes from what it already knows. Failing to write it never fails the action.
pub(crate) fn auto_note(core: &Core, actor: &Actor, project_id: &str, kind: &str, line: &str) {
    let by = match (actor, core.registry()) {
        (Actor::Agent { id }, Ok(r)) => r
            .agents
            .iter()
            .find(|a| a.id == *id)
            .map(|a| a.name.clone()),
        _ => None,
    };
    auto_note_by(core, project_id, kind, line, by.as_deref());
}

pub(crate) fn auto_note_by(
    core: &Core,
    project_id: &str,
    kind: &str,
    line: &str,
    by: Option<&str>,
) {
    let Ok(r) = core.registry() else { return };
    let Some(p) = r.projects.iter().find(|p| p.id == project_id) else {
        return;
    };
    // Only a project that keeps notes gets them: PCTL makes no folder in a project by itself.
    if !std::path::Path::new(&p.root).join("AGENTS.docs").is_dir() {
        return;
    }
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let _ = crate::notes::add(
        &core.state,
        p,
        kind,
        &line,
        by.or(Some("pctl")),
        crate::now(),
    );
}

fn rename_session_observed(core: &Core, old: &str, id: &str, name: &str) -> Result<Value> {
    let queues = crate::tellq::rename_locks(&core.state, old, name)?;
    let mut done = core.rename_agent(id, old, name)?;
    if done["changed"] == true {
        crate::tellq::rename_files(&core.state, old, name)?;
        core.layout_rename(old, name);
    }
    drop(queues);
    done["harness_name"] = core.name_harness(name, false, false);
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_main_handover_by_stopped_main() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("AGENTS.docs")).unwrap();
        let core = Core::new(d.path().join("s"), "/unused/tmux".into()).unwrap();
        let project = core.register_project("demo", d.path()).unwrap();
        let main = core
            .register_agent(
                &project.id,
                "old-main",
                d.path(),
                vec!["bash".into()],
                "generic",
            )
            .unwrap();
        let next = core
            .register_agent(
                &project.id,
                "next",
                d.path(),
                vec!["bash".into()],
                "generic",
            )
            .unwrap();
        let actor = Actor::Agent {
            id: main.id.clone(),
        };
        assert!(core.registry().unwrap().runs.is_empty());
        let set = |session: &str| {
            do_action(
                &core,
                &actor,
                Action::SetMain {
                    project: project.id.clone(),
                    session: session.into(),
                },
            )
            .into_result()
        };
        assert_eq!(set(&main.id).unwrap()["changed"], false);
        assert!(core.registry().unwrap().projects[0].main_agent_id.is_none());
        set(&next.id).unwrap();
        assert_eq!(
            core.registry()
                .unwrap()
                .project_main(&project.id)
                .unwrap()
                .unwrap()
                .id,
            next.id
        );
        let notes = std::fs::read_to_string(d.path().join("AGENTS.docs/notes.md")).unwrap();
        assert!(
            notes.contains("main of demo is now next (handed over by old-main)"),
            "{notes}"
        );
    }

    const QUEUE_BUSY: &str = "busy: input delivery in progress; retry rename";

    // Parallel tests can fork while a queue lock is held, retaining it until exec/exit.
    fn retry_rename(mut rename: impl FnMut() -> Result<Value>) -> Result<Value> {
        for attempt in 0..100 {
            match rename() {
                Err(error) if error.to_string() == QUEUE_BUSY && attempt < 99 => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                result => return result,
            }
        }
        unreachable!("the final attempt always returns")
    }

    #[test]
    fn rename_retry_is_bounded_and_only_retries_queue_busy() {
        for (message, expected_calls) in [("stale_name", 1), (QUEUE_BUSY, 100)] {
            let mut calls = 0;
            let error = retry_rename(|| {
                calls += 1;
                Err(anyhow!(message))
            })
            .unwrap_err();
            assert_eq!(error.to_string(), message);
            assert_eq!(calls, expected_calls);
        }
    }

    #[test]
    fn concurrent_rename_rejects_an_old_name_observed_before_queue_locks() {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "tmux".into()).unwrap();
        let p = core.register_project("demo", d.path()).unwrap();
        let a = core
            .register_agent(&p.id, "first", d.path(), vec!["/bin/cat".into()], "generic")
            .unwrap();
        crate::tellq::push(&core.state, "first", "run-1", "kept input").unwrap();
        // Request 2 observes first/id, then request 1 completes before request 2 takes its locks.
        let (old, id) = resolve(&core, &a.id).unwrap();
        // A concurrent fork can retain a queue lock after its parent's guard is dropped.
        let queues = crate::tellq::rename_locks(&core.state, "first", "middle").unwrap();
        let mut inherited = Some(queues[0].try_clone().unwrap());
        drop(queues);
        retry_rename(|| {
            let result = do_action(
                &core,
                &Actor::Person {
                    device: "test".into(),
                },
                Action::SessionRename {
                    target: a.id.clone(),
                    name: "middle".into(),
                },
            )
            .into_result();
            if let Some(inherited) = inherited.take() {
                assert_eq!(result.as_ref().unwrap_err().to_string(), QUEUE_BUSY);
                assert_eq!(core.registry().unwrap().agents[0].name, "first");
                assert_eq!(crate::tellq::len(&core.state, "first"), 1);
                assert_eq!(crate::tellq::len(&core.state, "middle"), 0);
                drop(inherited);
            }
            result
        })
        .unwrap();
        let error =
            retry_rename(|| rename_session_observed(&core, &old, &id, "final")).unwrap_err();
        assert!(error.to_string().contains("stale"), "{error:#}");
        assert_eq!(core.registry().unwrap().agents[0].name, "middle");
        assert_eq!(crate::tellq::len(&core.state, "middle"), 1);
        assert_eq!(crate::tellq::len(&core.state, "final"), 0);
        retry_rename(|| {
            do_action(
                &core,
                &Actor::Person {
                    device: "test".into(),
                },
                Action::SessionRename {
                    target: a.id.clone(),
                    name: "final".into(),
                },
            )
            .into_result()
        })
        .unwrap();
        assert_eq!(crate::tellq::len(&core.state, "middle"), 0);
        assert_eq!(crate::tellq::len(&core.state, "final"), 1);
    }

    /// A core with one registered session `w` whose current run is `run-b`; nothing is running.
    fn core_with_run_b() -> (tempfile::TempDir, Core, String) {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "tmux".into()).unwrap();
        let p = core.register_project("demo", d.path()).unwrap();
        let a = core
            .register_agent(&p.id, "w", d.path(), vec!["/bin/true".into()], "generic")
            .unwrap();
        let _lock = core.lock().unwrap();
        let mut r = core.registry().unwrap();
        r.runs.push(crate::Run {
            id: "run-b".into(),
            agent_id: a.id.clone(),
            project_id: p.id.clone(),
            server_instance: "srv".into(),
            session: "$0".into(),
            pane: "%1".into(),
            window: "@1".into(),
            pid: "1".into(),
            process_start: "t".into(),
            started_at: 1,
            running_build: None,
            context_at_start: None,
            context_now: None,
            extra: Default::default(),
        });
        core.save(&r).unwrap();
        (d, core, a.id)
    }

    /// Every action checks the (agent, run) it was decided on before anything else, recovery included:
    /// a run that is not the one seen (here B, current, where run A was seen) refuses `stale_run`.
    #[test]
    fn a_restart_decided_on_run_a_refuses_before_any_recovery_of_run_b() {
        let (_d, core, agent) = core_with_run_b();
        let e = core
            .session_restart_seen(
                "w",
                false,
                false,
                &Seen {
                    agent: Some(agent),
                    run: Some("run-a".into()),
                },
            )
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("stale_run"), "{e}");
        assert!(
            core.registry()
                .unwrap()
                .runs
                .iter()
                .any(|x| x.id == "run-b")
        );
    }

    /// A start (or a restart that starts) decided on one registration never launches another that
    /// took the name, and one decided with no run never recovers or starts over a run that appeared.
    #[test]
    fn a_start_launches_only_the_registration_and_run_state_it_was_decided_on() {
        let (_d, core, agent) = core_with_run_b();
        let rebound = Seen {
            agent: Some("another-registration".into()),
            run: Some("run-b".into()),
        };
        let e = core
            .session_start_seen("w", false, &rebound)
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("changed:"), "{e}");
        let appeared = Seen {
            agent: Some(agent),
            run: None,
        };
        let e = core
            .session_start_seen("w", false, &appeared)
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("stale_run"), "{e}");
        assert!(
            core.registry()
                .unwrap()
                .runs
                .iter()
                .any(|x| x.id == "run-b")
        );
    }

    /// Restart reads the session again after it checked it; each later step is bound to the checked
    /// registration and run, so a replacement that lands in between is refused, not restarted.
    #[test]
    fn a_restart_after_the_check_acts_only_on_the_registration_and_run_it_checked() {
        let (_d, core, agent) = core_with_run_b();
        let a = core
            .by_name(&core.registry().unwrap(), "w")
            .unwrap()
            .clone();
        let seen = Seen {
            agent: Some(agent.clone()),
            run: Some("run-a".into()),
        };
        // the status read after the check shows run B (live or lost) in place of run A
        let view = json!({"agent_id": agent, "run_id": "run-b", "status": "lost"});
        let e = crate::session::same_session_run(&view, &a, &seen)
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("stale_run"), "{e}");
        // ... or another registration that took the name
        let view = json!({"agent_id": "another", "run_id": "run-a", "status": "idle"});
        let e = crate::session::same_session_run(&view, &a, &seen)
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("changed:"), "{e}");
        // the run seen is still what is read: fine
        let view = json!({"agent_id": agent, "run_id": "run-a", "status": "idle"});
        assert!(crate::session::same_session_run(&view, &a, &seen).is_ok());
        // dropping a lost run under the lock refuses a run that is not the one seen
        let e = core.drop_lost_run(&a, &seen).unwrap_err().to_string();
        assert!(e.starts_with("stale_run"), "{e}");
        // and the restart itself is by the run seen: run B is not restarted on run A's say
        let e = core
            .restart(&agent, "run-a", false)
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("stale_run"), "{e}");
        assert!(
            core.registry()
                .unwrap()
                .runs
                .iter()
                .any(|x| x.id == "run-b")
        );
    }

    /// One action at a time on a session: a second waits for the first, and an action that calls
    /// another on the same session (the same thread) does not wait for itself.
    #[test]
    fn the_operation_lock_of_a_session_excludes_another_action_on_it_but_not_itself() {
        let (_d, core, agent) = core_with_run_b();
        let order = Mutex::new(vec![]);
        let first = core.op_lock(&agent).unwrap();
        let inner = core.op_lock(&agent).unwrap();
        std::thread::scope(|scope| {
            let second = scope.spawn(|| {
                let _held = core.op_lock(&agent).unwrap();
                order.lock().unwrap().push("second");
            });
            std::thread::sleep(Duration::from_millis(400));
            order.lock().unwrap().push("first");
            drop(inner);
            drop(first);
            second.join().unwrap();
        });
        assert_eq!(*order.lock().unwrap(), ["first", "second"]);
        assert!(
            core.op_lock("not a session id").is_ok(),
            "no session, no lock, no error"
        );
    }

    /// A restart that starts a fresh conversation forgets the saved one only after the run to restart
    /// has been checked, under the same lock: a refused restart leaves the replacement run's
    /// conversation as it was.
    #[test]
    fn a_refused_new_restart_keeps_the_replacement_runs_saved_conversation() {
        let (_d, core, agent) = core_with_run_b();
        {
            let _lock = core.lock().unwrap();
            let mut r = core.registry().unwrap();
            r.agents
                .iter_mut()
                .find(|x| x.id == agent)
                .unwrap()
                .set_conversation(Some("saved-thread".into()));
            core.save(&r).unwrap();
        }
        let e = core
            .restart_fresh(&agent, "run-a", false)
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("stale_run"), "{e}");
        let r = core.registry().unwrap();
        let a = r.agents.iter().find(|x| x.id == agent).unwrap();
        assert_eq!(a.conversation.as_deref(), Some("saved-thread"));
        assert!(r.runs.iter().any(|x| x.id == "run-b"));
    }

    /// A fake tmux that notes, at every call, which runs `registry.json` holds and what it was asked,
    /// and reports a server (SRV) only while `server` exists. Three sessions with a lost run each:
    /// `skipped` (its conversation is unknown, so it cannot start), `startable` and `busy`.
    struct RestoreWorld {
        _d: tempfile::TempDir,
        core: Core,
        log: std::path::PathBuf,
        ids: [String; 3],
    }

    fn restore_world(server: bool) -> RestoreWorld {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let (reg, log) = (d.path().join("s/registry.json"), d.path().join("log"));
        let flag = d.path().join("server");
        if server {
            std::fs::write(&flag, "").unwrap();
        }
        let tmux = d.path().join("tmux");
        std::fs::write(
            &tmux,
            format!(
                "#!/bin/sh\ncmd=\"\"\nfor a in \"$@\"; do case \"$a\" in show-options|list-panes|list-sessions|new-session|new-window|set-option) cmd=$a; break;; esac; done\n(grep -o 'run-[a-z]*' '{reg}' | sort -u | tr '\\n' ' '; echo \"| $cmd\") >> '{log}'\ncase \"$cmd\" in show-options) [ -e '{flag}' ] && echo SRV || exit 1;; esac\nexit 0\n",
                reg = reg.display(),
                log = log.display(),
                flag = flag.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
        let core = Core::new(d.path().join("s"), tmux).unwrap();
        let p = core.register_project("demo", d.path()).unwrap();
        let add = |name: &str, argv: &str| {
            core.register_agent(&p.id, name, d.path(), vec![argv.into()], "generic")
                .unwrap()
        };
        let agents = [
            (add("skipped", "/usr/local/bin/claude"), "run-skipped"),
            (add("startable", "/bin/true"), "run-startable"),
            (add("busy", "/bin/true"), "run-busy"),
        ];
        {
            let _lock = core.lock().unwrap();
            let mut r = core.registry().unwrap();
            r.server_instance = "SRV".into();
            for (agent, run) in &agents {
                r.runs.push(crate::Run {
                    id: (*run).into(),
                    agent_id: agent.id.clone(),
                    project_id: p.id.clone(),
                    server_instance: "SRV".into(),
                    session: "$0".into(),
                    pane: format!("%{run}"),
                    window: "@1".into(),
                    pid: "1".into(),
                    process_start: "t".into(),
                    started_at: 1,
                    running_build: None,
                    context_at_start: None,
                    context_now: None,
                    extra: Default::default(),
                });
            }
            core.save(&r).unwrap();
        }
        let ids = [
            agents[0].0.id.clone(),
            agents[1].0.id.clone(),
            agents[2].0.id.clone(),
        ];
        RestoreWorld {
            _d: d,
            core,
            log,
            ids,
        }
    }

    impl RestoreWorld {
        fn runs(&self) -> Vec<String> {
            let mut v: Vec<String> = self
                .core
                .registry()
                .unwrap()
                .runs
                .iter()
                .map(|x| x.id.clone())
                .collect();
            v.sort();
            v
        }
        /// Every tmux call saw these runs in the registry.
        fn always_held(&self, runs: &[&str]) -> bool {
            let seen = std::fs::read_to_string(&self.log).unwrap_or_default();
            seen.lines().all(|l| runs.iter().all(|r| l.contains(r)))
        }
        fn restore(&self, new: bool) -> String {
            std::thread::scope(|s| s.spawn(|| self.core.session_restore(new)).join().unwrap())
                .unwrap()
                .to_string()
        }
    }

    /// With a server: each lost session in place. The run of a session that cannot start is in the
    /// registry at every moment, and a session another action is working on is left exactly as it was.
    #[test]
    fn restore_handles_each_lost_session_in_place_and_leaves_a_busy_one_alone() {
        let w = restore_world(true);
        let held = w.core.op_lock(&w.ids[2]).unwrap();
        let text = w.restore(false);
        drop(held);
        assert!(text.contains("conversation_unknown"), "{text}");
        assert!(text.contains("left as it was"), "{text}");
        assert!(
            w.runs().contains(&"run-skipped".to_string())
                && w.runs().contains(&"run-busy".to_string()),
            "{:?}",
            w.runs()
        );
        assert!(
            w.always_held(&["run-skipped", "run-busy"]),
            "{}",
            std::fs::read_to_string(&w.log).unwrap()
        );
    }

    /// The first reading is stale: the lost run it names is not the session's run any more (a start
    /// finished in between). Nothing is touched: no conversation cleared, no run dropped or started,
    /// with or without a server.
    #[test]
    fn restore_acts_only_on_the_same_lost_run_after_it_holds_the_session() {
        for server in [true, false] {
            let w = restore_world(server);
            let mut stale = w
                .core
                .registry()
                .unwrap()
                .runs
                .iter()
                .find(|x| x.id == "run-startable")
                .unwrap()
                .clone();
            stale.id = "run-old".into();
            {
                let _lock = w.core.lock().unwrap();
                let mut r = w.core.registry().unwrap();
                r.agents
                    .iter_mut()
                    .find(|a| a.id == w.ids[1])
                    .unwrap()
                    .set_conversation(Some("saved-thread".into()));
                w.core.save(&r).unwrap();
            }
            let text = std::thread::scope(|s| {
                s.spawn(|| w.core.restore_lost(true, vec![stale]))
                    .join()
                    .unwrap()
            })
            .unwrap()
            .to_string();
            assert!(text.contains("changed:"), "{server}: {text}");
            let r = w.core.registry().unwrap();
            assert_eq!(
                r.agents
                    .iter()
                    .find(|a| a.id == w.ids[1])
                    .unwrap()
                    .conversation
                    .as_deref(),
                Some("saved-thread"),
                "{server}: the conversation of the run that took its place"
            );
            assert!(w.runs().contains(&"run-startable".to_string()));
            let seen = std::fs::read_to_string(&w.log).unwrap_or_default();
            assert!(
                !seen.contains("new-window") && !seen.contains("new-session"),
                "{server}: nothing started: {seen}"
            );
        }
    }

    /// Without a server a session in use by another action cannot be hidden to bring one up: the
    /// restore changes nothing, and every run is in the registry at every tmux call.
    #[test]
    fn restore_without_a_server_does_not_hide_a_busy_session() {
        let w = restore_world(false);
        let held = w.core.op_lock(&w.ids[2]).unwrap();
        let text = w.restore(false);
        drop(held);
        assert!(
            text.contains("nothing changed"),
            "{text} :: {}",
            std::fs::read_to_string(&w.log).unwrap_or_default()
        );
        assert_eq!(w.runs(), ["run-busy", "run-skipped", "run-startable"]);
        assert!(
            w.always_held(&["run-skipped", "run-startable", "run-busy"]),
            "{}",
            std::fs::read_to_string(&w.log).unwrap_or_default()
        );
    }

    /// Without a server and with another session busy, `restore --new` refuses before it clears any
    /// saved conversation: busy is checked first, then anything is mutated.
    #[test]
    fn restore_new_without_a_server_checks_busy_before_it_clears_a_conversation() {
        let w = restore_world(false);
        {
            let _lock = w.core.lock().unwrap();
            let mut r = w.core.registry().unwrap();
            r.agents
                .iter_mut()
                .find(|a| a.id == w.ids[1])
                .unwrap()
                .set_conversation(Some("saved-thread".into()));
            w.core.save(&r).unwrap();
        }
        let held = w.core.op_lock(&w.ids[2]).unwrap();
        let text = w.restore(true);
        drop(held);
        assert!(text.contains("nothing changed"), "{text}");
        let r = w.core.registry().unwrap();
        assert_eq!(
            r.agents
                .iter()
                .find(|a| a.id == w.ids[1])
                .unwrap()
                .conversation
                .as_deref(),
            Some("saved-thread"),
            "the conversation of the session that could not start: {text}"
        );
        assert_eq!(w.runs(), ["run-busy", "run-skipped", "run-startable"]);
    }

    /// Every check, then every mutation: the saved conversation `restore --new` forgets goes only
    /// when the bootstrap's own last preconditions hold. A session's run that appears in the
    /// registry after the early checks (a start that finished meanwhile, held by another action) makes
    /// the bootstrap refuse, and the conversation is as it was.
    #[test]
    fn restore_new_keeps_the_conversation_when_the_bootstrap_refuses_late() {
        let w = restore_world(false);
        let b = w.ids[2].clone();
        {
            let _lock = w.core.lock().unwrap();
            let mut r = w.core.registry().unwrap();
            // the busy session has no run yet: the early checks see only the two others
            r.runs.retain(|x| x.id != "run-busy");
            r.agents
                .iter_mut()
                .find(|a| a.id == w.ids[1])
                .unwrap()
                .set_conversation(Some("saved-thread".into()));
            w.core.save(&r).unwrap();
        }
        // after the early checks and before the bootstrap, B's run is committed by an action that
        // holds B (the way a finished Start would leave it)
        let text = std::thread::scope(|s| {
            s.spawn(|| {
                crate::session::BEFORE_BOOTSTRAP.with_borrow_mut(|hook| {
                    *hook = Some(Box::new(move |core: &Core| {
                        let _lock = core.lock().unwrap();
                        let mut r = core.registry().unwrap();
                        let mut run = r.runs[0].clone();
                        run.id = "run-late".into();
                        run.agent_id = b.clone();
                        r.runs.push(run);
                        core.save(&r).unwrap();
                    }));
                });
                w.core.session_restore(true)
            })
            .join()
            .unwrap()
        })
        .unwrap()
        .to_string();
        assert!(text.contains("nothing changed"), "{text}");
        let r = w.core.registry().unwrap();
        assert_eq!(
            r.agents
                .iter()
                .find(|a| a.id == w.ids[1])
                .unwrap()
                .conversation
                .as_deref(),
            Some("saved-thread"),
            "{text}"
        );
    }

    /// Without a server, when every start is refused (a pending launch intent), the original lost
    /// records are all still there and the refusal is reported once.
    #[test]
    fn restore_without_a_server_keeps_the_lost_records_when_no_start_succeeds() {
        let w = restore_world(false);
        // the busy session's run is not there: only two sessions take part
        {
            let _lock = w.core.lock().unwrap();
            let mut r = w.core.registry().unwrap();
            r.runs.retain(|x| x.id != "run-busy");
            w.core.save(&r).unwrap();
        }
        std::fs::write(
            w.core.state.join(format!("pending-{}.json", w.ids[1])),
            "{}",
        )
        .unwrap();
        let text = w.restore(false);
        assert_eq!(
            text.matches("unresolved launch intent").count(),
            1,
            "{text}"
        );
        assert_eq!(w.runs(), ["run-skipped", "run-startable"], "{text}");
    }

    /// The policy decided on dead run A; before the mechanism ran, the session was started again
    /// and its new run B is what the registry holds. The mechanism ends run A or nothing: never B.
    #[test]
    fn a_remove_decided_on_a_dead_run_does_not_end_a_replacement_run() {
        let (_d, core, agent) = core_with_run_b();
        let who = Who {
            caller: policy::Caller::App,
            label: String::new(),
            agent: None,
            project: None,
        };
        let facts = Facts {
            run: Run::Dead,
            ..Facts::of(who.caller)
        };
        let seen = Seen {
            agent: Some(agent.clone()),
            run: Some("run-a".into()),
        };
        let permit = policy::decide(&who, &facts, seen, RemoveSession("w".into())).unwrap();
        assert_eq!(permit.mode(), Mode::EndDeadRunFirst);
        let e = remove_session(&core, permit).unwrap_err().to_string();
        assert!(e.starts_with("stale_run"), "{e}");
        let r = core.registry().unwrap();
        assert!(
            r.agents.iter().any(|a| a.id == agent) && r.runs.iter().any(|x| x.id == "run-b"),
            "the replacement run and its session are untouched"
        );
    }

    /// What `do_action` adds to a batch of the app's keys, before and after the tmux call.
    #[test]
    fn the_bookkeeping_of_a_typed_batch_costs_microseconds() {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "tmux".into()).unwrap();
        let actor = Actor::Person {
            device: "app/0123456789abcdef".into(),
        };
        let start = Instant::now();
        let n = 20_000;
        for _ in 0..n {
            let _acting = Acting::set(&actor);
            let keys = vec![(true, "x".to_string())];
            let action = Action::Keys {
                target: "agent".into(),
                run: Some("run-1".into()),
                keys,
                via: None,
                shell: false,
                seen: None,
            };
            std::hint::black_box(&action);
            audit_burst(&core, "run-1", "keys");
        }
        let each = start.elapsed() / n;
        eprintln!("bookkeeping per batch: {each:?}");
        assert!(each < Duration::from_micros(100), "{each:?}");
    }
    #[test]
    fn review_refused_no_server_restore_new_keeps_the_saved_conversation() {
        let w = restore_world(false);
        {
            let _lock = w.core.lock().unwrap();
            let mut r = w.core.registry().unwrap();
            r.agents
                .iter_mut()
                .find(|a| a.id == w.ids[0])
                .unwrap()
                .set_conversation(Some("saved-thread".into()));
            w.core.save(&r).unwrap();
        }
        let held = w.core.op_lock(&w.ids[2]).unwrap();
        let text = w.restore(true);
        drop(held);
        let r = w.core.registry().unwrap();
        let saved = &r
            .agents
            .iter()
            .find(|a| a.id == w.ids[0])
            .unwrap()
            .conversation;
        println!("native no-server restore --new={text}; conversation={saved:?}");
        assert!(text.contains("nothing changed"));
        assert_eq!(w.runs(), ["run-busy", "run-skipped", "run-startable"]);
        assert_eq!(
            saved.as_deref(),
            Some("saved-thread"),
            "whole restore refusal must not forget the saved conversation"
        );
    }

    struct ReviewRestoreChild(std::process::Child);
    impl Drop for ReviewRestoreChild {
        fn drop(&mut self) {
            let pid = self.0.id();
            let _ = self.0.kill();
            let _ = self.0.wait();
            println!("owned restore witness {pid} reaped");
        }
    }
    #[test]
    fn review_restore_real_process_survivor_keeps_the_run_and_conversation() {
        let child = ReviewRestoreChild(
            crate::child_command("/bin/sleep")
                .arg("120")
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id().to_string();
        let birth = crate::process_start(&pid).unwrap();
        for server in [true, false] {
            for new in [true, false] {
                let w = restore_world(server);
                {
                    let _lock = w.core.lock().unwrap();
                    let mut r = w.core.registry().unwrap();
                    r.runs.retain(|x| x.id == "run-startable");
                    r.runs[0].pid = pid.clone();
                    r.runs[0].process_start = birth.clone();
                    r.agents
                        .iter_mut()
                        .find(|x| x.id == w.ids[1])
                        .unwrap()
                        .set_conversation(Some("saved-thread".into()));
                    assert!(!crate::process_ended(&r.runs[0]).unwrap());
                    w.core.save(&r).unwrap();
                }
                let result = w.core.session_restore(new);
                if server {
                    assert!(result.unwrap().to_string().contains("old_process_survived"));
                } else {
                    assert!(
                        result
                            .unwrap_err()
                            .to_string()
                            .contains("old_process_survived")
                    );
                }
                assert_eq!(w.runs(), ["run-startable"]);
                assert_eq!(
                    w.core
                        .registry()
                        .unwrap()
                        .agents
                        .iter()
                        .find(|x| x.id == w.ids[1])
                        .unwrap()
                        .conversation
                        .as_deref(),
                    Some("saved-thread")
                );
                let seen = std::fs::read_to_string(&w.log).unwrap_or_default();
                assert!(
                    !seen.contains("new-session") && !seen.contains("new-window"),
                    "{seen}"
                );
            }
        }
    }
    #[test]
    fn review_restore_process_witness_matches_birth_and_refuses_a_start_beside_a_survivor() {
        let child = ReviewRestoreChild(
            crate::child_command("/bin/sleep")
                .arg("120")
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id().to_string();
        let birth = crate::process_start(&pid).unwrap();
        let w = restore_world(true);
        let mut original = {
            let _lock = w.core.lock().unwrap();
            let mut r = w.core.registry().unwrap();
            r.runs.retain(|x| x.id == "run-startable");
            r.runs[0].pid = pid.clone();
            r.runs[0].process_start = birth;
            w.core.save(&r).unwrap();
            r.runs[0].clone()
        };
        assert!(!crate::process_ended(&original).unwrap());
        original.process_start = "not-that-birth".into();
        assert!(crate::process_ended(&original).unwrap());
        let seen = policy::Seen {
            agent: Some(w.ids[1].clone()),
            run: Some("run-startable".into()),
        };
        let error = w
            .core
            .session_start_seen("startable", false, &seen)
            .unwrap_err()
            .to_string();
        assert!(error.contains("old_process_survived"), "{error}");
        assert_eq!(w.runs(), ["run-startable"]);
    }
    #[test]
    fn review_resume_busy_bootstrap_keeps_the_saved_conversation() {
        let w = restore_world(false);
        {
            let _lock = w.core.lock().unwrap();
            let mut r = w.core.registry().unwrap();
            r.agents
                .iter_mut()
                .find(|a| a.id == w.ids[0])
                .unwrap()
                .set_conversation(Some("saved-thread".into()));
            w.core.save(&r).unwrap();
        }
        let held = w.core.op_lock(&w.ids[2]).unwrap();
        let text = w.restore(false);
        drop(held);
        let r = w.core.registry().unwrap();
        let saved = &r
            .agents
            .iter()
            .find(|a| a.id == w.ids[0])
            .unwrap()
            .conversation;
        println!("native no-server restore resume={text}; conversation={saved:?}");
        assert!(text.contains("nothing changed"));
        assert_eq!(w.runs(), ["run-busy", "run-skipped", "run-startable"]);
        assert_eq!(
            saved.as_deref(),
            Some("saved-thread"),
            "whole restore refusal must not forget the saved conversation"
        );
    }
}
