use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Claude,
    Codex,
    Opencode,
}

impl Kind {
    pub const ALL: [Self; 3] = [Self::Claude, Self::Codex, Self::Opencode];
    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Opencode => "opencode",
        }
    }
    pub fn quit(self) -> &'static str {
        match self {
            Self::Codex => "/quit",
            Self::Claude | Self::Opencode => "/exit",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Accepted,
    Reworked,
    Escalated,
    Abandoned,
}

/// Runtime projection only; these states are never appended to the roster.
///
/// | from    | event or fact                               | to      |
/// |---------|---------------------------------------------|---------|
/// | (none)  | `started` (records the asked conversation)  | live    |
/// | live    | Herdr agent with the name leaves (quit, crash, server restart) | resting |
/// | live    | `session` (the harness reports its own conversation) | live |
/// | resting | `restored` (restore or restart started the harness again) | live |
/// | resting | `pctl msg` / `tell`: held in the Herdr queue, flushed once live | resting |
/// | any     | `closed`                                    | closed  |
#[derive(Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum Session<'a> {
    Live {
        pane: &'a str,
        status: &'a str,
    },
    Resting {
        #[serde(skip_serializing_if = "Option::is_none")]
        conversation: Option<&'a str>,
    },
    Closed {
        outcome: Outcome,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CreatedTab {
    pub tab: String,
    pub pane: String,
    pub terminal: String,
    #[serde(default)]
    pub expires: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "event", rename_all = "lowercase")]
pub enum Event {
    Project {
        t: u64,
        project: String,
        root: PathBuf,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        correction: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
    },
    Started {
        t: u64,
        name: String,
        project: String,
        role: String,
        kind: Kind,
        argv: Vec<String>,
        cwd: PathBuf,
        by: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        brief: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        created: Option<CreatedTab>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        appeared: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conversation: Option<String>,
    },
    Restored {
        t: u64,
        name: String,
        pane: String,
        tab: String,
        terminal: String,
        conversation: String,
        by: String,
    },
    /// Restore closed the session's old home (a tab Herdr's native resume would relaunch into)
    /// after the new tab's harness showed the same conversation.
    #[serde(rename = "leftover_closed")]
    LeftoverClosed {
        t: u64,
        name: String,
        pane: String,
        tab: String,
        conversation: String,
    },
    Appeared {
        t: u64,
        name: String,
    },
    Session {
        t: u64,
        name: String,
        conversation: String,
    },
    Closed {
        t: u64,
        name: String,
        outcome: Outcome,
        #[serde(skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        by: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        conversation: Option<String>,
    },
    Task(super::ledger::Task),
    Run(super::ledger::Run),
    Turn(super::ledger::Turn),
    Result(super::ledger::Report),
    Verdict(super::ledger::Verdict),
    Told(super::ledger::Told),
    NoticeRetry {
        t: u64,
        task: String,
        ask: Option<String>,
        transition: String,
    },
    Quiet(super::ledger::Quiet),
    Phase(super::ledger::PhaseChange),
    QueuedFollow(super::ledger::QueuedFollow),
    FollowError(super::ledger::FollowError),
    FollowTaken {
        t: u64,
        task: String,
    },
    Loop(super::ledger::Loop),
    Usage(super::ledger::Usage),
    Ask(super::inbox::Ask),
    Answer(super::inbox::Answer),
    Withdraw(super::inbox::Withdraw),
    Delegate(super::inbox::Delegate),
    Applied(super::inbox::Applied),
    MainTold {
        t: u64,
        project: String,
        handover: String,
    },
    Main {
        #[serde(default)]
        handover: Option<super::ledger::Handover>,
        t: u64,
        project: String,
        name: String,
    },
    #[serde(other, skip_serializing)]
    Unknown,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub project: String,
    pub role: String,
    pub kind: Kind,
    pub cwd: PathBuf,
    pub argv: Vec<String>,
    pub conversation: Option<String>,
    pub asked: Option<String>,
    pub closed: Option<Outcome>,
    pub created: Option<CreatedTab>,
    pub appeared: bool,
    /// The pane PCTL last started this session in (add or restore).
    pub home: Option<String>,
}

#[derive(Default)]
pub struct Roster {
    pub projects: BTreeMap<String, PathBuf>,
    pub entries: BTreeMap<String, Entry>,
    pub mains: BTreeMap<String, String>,
    pub handovers: BTreeMap<String, super::ledger::Handover>,
    pub closed_unmanaged: BTreeMap<String, (Outcome, Option<String>)>,
    pub tasks: BTreeMap<String, super::ledger::TaskRecord>,
    pub inbox: BTreeMap<String, super::inbox::Item>,
    pub delegates: BTreeMap<String, String>,
    pub problems: BTreeMap<String, String>,
}
impl Roster {
    fn apply(&mut self, event: Event) {
        match event {
            Event::Unknown => {}
            Event::Ask(ask) => {
                let order = self.inbox.len();
                self.inbox
                    .entry(ask.id.clone())
                    .or_insert(super::inbox::Item {
                        ask,
                        answer: None,
                        withdraw: None,
                        applied: None,
                        told: false,
                        order,
                    });
            }
            Event::Answer(answer) => {
                if let Some(item) = self.inbox.get_mut(&answer.ask)
                    && item.open()
                {
                    item.answer = Some(answer);
                }
            }
            Event::Withdraw(withdraw) => {
                if let Some(item) = self.inbox.get_mut(&withdraw.ask)
                    && item.open()
                {
                    item.withdraw = Some(withdraw);
                }
            }
            Event::Applied(applied) => {
                if let Some(item) = self.inbox.get_mut(&applied.ask)
                    && item.answer.is_some()
                    && item.applied.is_none()
                {
                    item.applied = Some(applied);
                }
            }
            Event::Delegate(delegate) => {
                if !delegate.revoke {
                    self.delegates.insert(delegate.project, delegate.name);
                } else if self.delegates.get(&delegate.project) == Some(&delegate.name) {
                    self.delegates.remove(&delegate.project);
                }
            }
            Event::Task(task) => {
                self.tasks
                    .insert(task.id.clone(), super::ledger::TaskRecord::new(task));
            }
            Event::Run(run) => {
                if let Some(task) = self.tasks.get_mut(&run.task) {
                    task.runs.push(run);
                }
            }
            Event::Turn(turn) => {
                if let Some(task) = self.tasks.get_mut(&turn.task) {
                    task.turns.push(turn);
                }
            }
            Event::Result(report) => {
                if let Some(task) = self.tasks.get_mut(&report.task) {
                    task.results.push(report);
                }
            }
            Event::Verdict(verdict) => {
                if let Some(task) = self.tasks.get_mut(&verdict.task) {
                    task.verdict_for = task.turn().map(|t| (t.attempt, t.n));
                    task.verdicts.push(verdict);
                }
            }
            Event::Told(told) => {
                if let Some(ask) = &told.ask
                    && let Some(item) = self.inbox.get_mut(ask)
                {
                    item.told = true;
                }
                if let Some(task) = self.tasks.get_mut(&told.task) {
                    task.told.push(told);
                }
            }
            Event::NoticeRetry {
                task,
                ask,
                transition,
                ..
            } => {
                if let Some(item) = ask.and_then(|id| self.inbox.get_mut(&id)) {
                    item.told = false;
                }
                if let Some(record) = self.tasks.get_mut(&task) {
                    record.told.retain(|t| t.transition != transition);
                }
            }
            Event::Loop(signal) => {
                if let Some(task) = self.tasks.get_mut(&signal.task) {
                    task.loops.push(signal);
                }
            }
            Event::FollowError(error) => {
                if let Some(task) = self.tasks.get_mut(&error.task) {
                    task.pending_follow = None;
                    task.follow_errors.push(error);
                }
            }
            Event::QueuedFollow(queued) => {
                if let Some(task) = self.tasks.get_mut(&queued.task) {
                    task.pending_follow = Some(queued);
                }
            }
            Event::FollowTaken { task, .. } => {
                if let Some(task) = self.tasks.get_mut(&task) {
                    task.pending_follow = None;
                }
            }
            Event::Phase(phase) => {
                if let Some(task) = self.tasks.get_mut(&phase.task) {
                    task.phases.push(phase);
                }
            }
            Event::Quiet(quiet) => {
                if let Some(task) = self.tasks.get_mut(&quiet.task) {
                    task.quiet.push(quiet);
                }
            }
            Event::Usage(usage) => {
                if let Some(task) = self.tasks.get_mut(&usage.task) {
                    task.usage.push(usage);
                }
            }

            Event::Project {
                project,
                root,
                correction,
                ..
            } => {
                if correction {
                    self.projects.insert(project, root);
                } else {
                    self.projects.entry(project).or_insert(root);
                }
            }
            Event::Started {
                name,
                project,
                role,
                kind,
                argv,
                cwd,
                created,
                appeared,
                conversation,
                ..
            } => {
                self.closed_unmanaged.remove(&name);
                self.entries.insert(
                    name.clone(),
                    Entry {
                        name,
                        project,
                        role,
                        kind,
                        cwd,
                        argv,
                        asked: conversation.clone(),
                        conversation,
                        closed: None,
                        home: created.as_ref().map(|c| c.pane.clone()),
                        created,
                        appeared,
                    },
                );
            }
            Event::Session {
                name, conversation, ..
            } => {
                if let Some(entry) = self.entries.get_mut(&name) {
                    entry.conversation = Some(conversation);
                }
            }
            Event::Restored {
                name,
                conversation,
                pane,
                ..
            } => {
                if let Some(entry) = self.entries.get_mut(&name) {
                    entry.home = Some(pane);
                    entry.asked = Some(conversation.clone());
                    entry.conversation = Some(conversation);
                }
            }
            Event::LeftoverClosed { .. } => {}
            Event::Appeared { name, .. } => {
                if let Some(entry) = self.entries.get_mut(&name) {
                    entry.appeared = true;
                }
            }
            Event::Closed {
                name,
                outcome,
                conversation,
                ..
            } => {
                if let Some(entry) = self.entries.get_mut(&name) {
                    entry.closed = Some(outcome);
                    if conversation.is_some() {
                        entry.conversation = conversation;
                    }
                } else {
                    self.closed_unmanaged.insert(name, (outcome, conversation));
                }
            }
            Event::MainTold {
                project, handover, ..
            } => {
                if let Some(current) = self.handovers.get_mut(&project)
                    && current.id == handover
                {
                    current.told = true;
                }
            }
            Event::Main {
                project,
                name,
                handover,
                ..
            } => {
                if let Some(handover) = handover {
                    self.handovers.insert(project.clone(), handover);
                } else {
                    self.handovers.remove(&project);
                }
                self.mains.insert(project, name);
            }
        }
    }
}

pub struct Log {
    path: PathBuf,
}
pub struct LockedLog {
    file: File,
}
impl Log {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }
    pub fn lock(&self) -> Result<LockedLog> {
        std::fs::create_dir_all(self.path.parent().context("roster parent")?)?;
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .mode(0o600)
            .open(&self.path)?;
        file.lock_exclusive()?;
        Ok(LockedLog { file })
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn try_lock(&self) -> Result<Option<LockedLog>> {
        std::fs::create_dir_all(self.path.parent().context("roster parent")?)?;
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .mode(0o600)
            .open(&self.path)?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(LockedLog { file })),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
    pub fn read(&self) -> Result<Roster> {
        match File::open(&self.path) {
            Ok(file) => {
                file.lock_shared()?;
                read(&file)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Roster::default()),
            Err(e) => Err(e.into()),
        }
    }
}
impl LockedLog {
    pub fn read(&self) -> Result<Roster> {
        read(&self.file)
    }
    pub fn append(&mut self, event: &Event) -> Result<()> {
        self.append_many(std::slice::from_ref(event))
    }
    pub fn append_many(&mut self, events: &[Event]) -> Result<()> {
        let mut bytes = Vec::new();
        for event in events {
            serde_json::to_writer(&mut bytes, event)?;
            bytes.push(b'\n');
        }
        self.file.write_all(&bytes)?;
        self.file.sync_data()?;
        Ok(())
    }
}
fn read(file: &File) -> Result<Roster> {
    use std::io::{Seek, SeekFrom};
    let mut file = file.try_clone()?;
    file.seek(SeekFrom::Start(0))?;
    let mut roster = Roster::default();
    let mut reader = BufReader::new(file);
    let mut bytes = Vec::new();
    let mut line = 0;
    let mut unknown = BTreeMap::<String, usize>::new();
    while reader.read_until(b'\n', &mut bytes)? != 0 {
        line += 1;
        ensure!(
            bytes.last() == Some(&b'\n'),
            "incomplete roster line {line}; preserve and repair before mutation"
        );
        let event: Event = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid roster line {line}"))?;
        if matches!(event, Event::Unknown) {
            #[derive(Deserialize)]
            struct Header {
                event: String,
            }
            let header: Header = serde_json::from_slice(&bytes)?;
            *unknown.entry(header.event).or_default() += 1;
        } else {
            roster.apply(event);
        }
        bytes.clear();
    }
    warn_unknown(&unknown);
    Ok(roster)
}
fn warn_unknown(kinds: &BTreeMap<String, usize>) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WARNED: AtomicBool = AtomicBool::new(false);
    if kinds.is_empty() || WARNED.swap(true, Ordering::Relaxed) {
        return;
    }
    let count: usize = kinds.values().sum();
    let mut names: Vec<_> = kinds
        .keys()
        .take(4)
        .map(|name| {
            let text: String = name
                .chars()
                .take(20)
                .map(|c| {
                    if c.is_control() || c.escape_debug().count() > 2 {
                        '_'
                    } else {
                        c
                    }
                })
                .collect();
            format!(
                "{:?}{}",
                text,
                if name.chars().count() > 20 { "…" } else { "" }
            )
        })
        .collect();
    if kinds.len() > 4 {
        names.push(format!("+{} more kinds", kinds.len() - 4));
    }
    eprintln!(
        "warning: skipped {count} unknown ledger events ({}); original lines retained",
        names.join(", ")
    );
}

pub fn path() -> Result<PathBuf> {
    let root = match std::env::var_os("XDG_STATE_HOME") {
        Some(root) => PathBuf::from(root),
        None => Path::new(&std::env::var_os("HOME").context("HOME is unset")?).join(".local/state"),
    };
    Ok(root.join("pctl/poh/roster.jsonl"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_explicit_corrections_replace_a_project_root() {
        let mut roster = Roster::default();
        for (path, correction) in [
            ("/first", false),
            ("/task-cwd", false),
            ("/correct", true),
            ("/another-task", false),
            ("/latest", true),
        ] {
            roster.apply(Event::Project {
                t: 1,
                project: "my-project".into(),
                root: path.into(),
                correction,
                by: None,
            });
        }
        assert_eq!(roster.projects["my-project"], PathBuf::from("/latest"));
    }
    #[test]
    fn fold_reopen_resets_outcome_and_conversation() {
        let temp = tempfile::tempdir().unwrap();
        let log = Log::new(temp.path().join("roster.jsonl"));
        let started = Event::Started {
            t: 1,
            name: "proj-worker".into(),
            project: "project".into(),
            role: "worker".into(),
            kind: Kind::Codex,
            argv: vec!["codex".into()],
            cwd: "/tmp".into(),
            by: "person".into(),
            brief: None,
            created: None,
            appeared: false,
            conversation: None,
        };
        let mut lock = log.lock().unwrap();
        lock.append(&started).unwrap();
        lock.append(&Event::Session {
            t: 2,
            name: "proj-worker".into(),
            conversation: "conv".into(),
        })
        .unwrap();
        lock.append(&Event::Closed {
            t: 3,
            name: "proj-worker".into(),
            outcome: Outcome::Accepted,
            note: None,
            by: "person".into(),
            conversation: None,
        })
        .unwrap();
        assert_eq!(
            lock.read().unwrap().entries["proj-worker"].closed,
            Some(Outcome::Accepted)
        );
        lock.append(&started).unwrap();
        let roster = lock.read().unwrap();
        assert_eq!(roster.entries["proj-worker"].closed, None);
        assert_eq!(roster.entries["proj-worker"].conversation, None);
    }
    #[test]
    fn asked_conversation_holds_until_reported_and_restore_sets_both() {
        let mut roster = Roster::default();
        roster.apply(Event::Started {
            t: 1,
            name: "proj-worker".into(),
            project: "project".into(),
            role: "worker".into(),
            kind: Kind::Codex,
            argv: vec!["codex".into()],
            cwd: "/tmp".into(),
            by: "person".into(),
            brief: None,
            created: None,
            appeared: false,
            conversation: Some("asked".into()),
        });
        let entry = &roster.entries["proj-worker"];
        assert_eq!(entry.conversation.as_deref(), Some("asked"));
        assert_eq!(entry.argv, ["codex"]);
        roster.apply(Event::Session {
            t: 2,
            name: "proj-worker".into(),
            conversation: "reported".into(),
        });
        let entry = &roster.entries["proj-worker"];
        assert_eq!(entry.conversation.as_deref(), Some("reported"));
        assert_eq!(entry.asked.as_deref(), Some("asked"));
        roster.apply(Event::Restored {
            t: 3,
            name: "proj-worker".into(),
            pane: "w1:p1".into(),
            tab: "w1:t1".into(),
            terminal: "term".into(),
            conversation: "reported".into(),
            by: "pctl".into(),
        });
        let entry = &roster.entries["proj-worker"];
        assert_eq!(entry.asked, entry.conversation);
    }
    #[test]
    fn future_lines_are_preserved_by_reads_and_known_appends() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("roster.jsonl");
        let original=b"{ \"event\" : \"future_schema\", \"unknown\" : {\"array\":[null,1,true]}, \"t\":\"future-time\" }\n";
        std::fs::write(&path, original).unwrap();
        let log = Log::new(path.clone());
        assert!(log.read().unwrap().projects.is_empty());
        let mut lock = log.lock().unwrap();
        assert!(lock.read().unwrap().projects.is_empty());
        lock.append(&Event::Project {
            t: 1,
            project: "known-project".into(),
            root: PathBuf::from("/tmp/known-project"),
            correction: false,
            by: None,
        })
        .unwrap();
        assert!(std::fs::read(&path).unwrap().starts_with(original));
        assert_eq!(lock.read().unwrap().projects.len(), 1);
    }
    #[test]
    fn malformed_unknown_json_and_malformed_known_events_remain_errors() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("roster.jsonl");
        for line in [
            "{\"event\":\"future_schema\",\"bad\":[}\n",
            "{\"event\":\"project\",\"t\":\"invalid\"}\n",
            "{\"not_an_event\":1}\n",
        ] {
            std::fs::write(&path, line).unwrap();
            assert!(Log::new(path.clone()).read().is_err(), "{line}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), line);
        }
    }
    #[test]
    fn torn_log_refuses_folding() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("roster.jsonl");
        std::fs::write(&path, b"{\"event\":").unwrap();
        assert!(Log::new(path).read().is_err());
    }
}
