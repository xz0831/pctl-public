//! PCTL's project records joined with Herdr's authoritative runtime facts.
mod access;
mod access_profile;
mod actor;
mod board;
pub mod claim;
pub mod client;
pub mod command;
pub mod harness;
pub mod inbox;
pub mod keys;
pub mod launch;
pub mod ledger;
mod locks;
mod notice;
mod open;
mod placement;
mod process;
pub mod projects;
mod reconcile;
mod restore;
pub mod roster;
pub mod runner;
mod signals;
mod stats;
pub(crate) mod storage;
pub mod tasks;
mod worktrees;

use anyhow::{Context, Result, bail, ensure};
use client::{ApiError, Client};
pub use restore::RestoreOutcome;
use roster::{Event, Kind, Log, Outcome, Roster, Session};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub struct Sessions {
    client: Client,
    log: Log,
}
pub fn check_explicit_state(state: &Path) -> Result<()> {
    let check = || -> Result<()> {
        let cwd = std::env::current_dir()?;
        let path = roster::path()?;
        let root = path.parent().context("POH directory")?;
        ensure!(
            access::resolved(&cwd.join(root))?.starts_with(access::resolved(&cwd.join(state))?),
            "POH root {} is outside --state {}",
            root.display(),
            state.display()
        );
        Ok(())
    };
    check().context("explicit --state must contain the POH root; set XDG_STATE_HOME to move the task/inbox ledger and run folders")
}
pub struct Add<'a> {
    pub name: &'a str,
    pub cwd: &'a Path,
    pub root: &'a Path,
    pub project: Option<&'a str>,
    pub argv: &'a [String],
    pub conversation: Option<&'a str>,
    pub brief: Option<&'a Path>,
    pub start_timeout_s: u64,
    pub project_root: Option<&'a Path>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .filter(|v| !v.is_empty())
        .with_context(|| format!("missing Herdr {key}"))
}
fn conversation(agent: &Value) -> Option<&str> {
    agent["agent_session"]["value"]
        .as_str()
        .filter(|v| !v.is_empty())
}
/// The native conversation the harness in `pane` shows: Herdr's report of it, or for Codex, which
/// reports nothing before its first turn, the rollout file (`rollout-...-<id>.jsonl`) its own
/// foreground process holds open. None when neither shows one.
pub fn native_conversation(client: &Client, agent: &Value) -> Option<String> {
    if let Some(reported) = conversation(agent) {
        return Some(reported.to_owned());
    }
    if agent["agent"] != "codex" {
        return None;
    }
    let pane = agent["pane_id"].as_str()?;
    let info = client
        .rpc("pane.process_info", json!({"pane_id":pane}))
        .ok()?;
    let mut found = BTreeSet::new();
    for process in info["process_info"]["foreground_processes"].as_array()? {
        let pid = process["pid"].as_u64()?.to_string();
        #[cfg(target_os = "macos")]
        let mut lsof = mdv::process::command("/usr/sbin/lsof");
        #[cfg(not(target_os = "macos"))]
        let mut lsof = mdv::process::command("/usr/bin/lsof");
        let out = lsof
            .args(["-a", "-p", &pid, "-d", "0-1024", "-Fn"])
            .output()
            .ok()?;
        for name in String::from_utf8_lossy(&out.stdout).lines() {
            let Some(file) = name
                .strip_prefix('n')
                .and_then(|path| Path::new(path).file_name()?.to_str())
            else {
                continue;
            };
            if let Some(stem) = file
                .strip_prefix("rollout-")
                .and_then(|f| f.strip_suffix(".jsonl"))
                && stem.len() > 36
                && let Ok(id) = uuid::Uuid::parse_str(&stem[stem.len() - 36..])
            {
                found.insert(id.to_string());
            }
        }
    }
    let mut found = found.into_iter();
    match (found.next(), found.next()) {
        (Some(one), None) => Some(one),
        _ => None,
    }
}
fn kind(argv: &[String]) -> Result<Kind> {
    let command = argv.first().context("argv must have an executable")?;
    Kind::ALL
        .into_iter()
        .find(|kind| command == kind.name())
        .context("Herdr supports explicit claude, codex or opencode commands on PATH")
}
/// The harness argv for a pane: resume `conversation` when given, and for Codex the pane
/// identity its tool shells need.
fn launch_args(
    kind: Kind,
    argv: &[String],
    conversation: Option<&str>,
    pane: &str,
    session: Option<&str>,
) -> Result<Vec<String>> {
    let mut args = argv.get(1..).unwrap_or_default().to_vec();
    if let Some(c) = conversation {
        // One selector: the saved command's own resume, continue or session choice goes first.
        args = without_selector(kind, &args);
        match kind {
            Kind::Codex => args.extend(["resume".into(), c.into()]),
            Kind::Claude => args.extend(["--resume".into(), c.into()]),
            Kind::Opencode => args.extend(["--session".into(), c.into()]),
        }
    }
    if kind == Kind::Codex {
        // Prepend so the same override reaches fresh and resume commands.
        // The pane word is index 1 here, 2 in the full argv (`launch::start`'s `codex_pane`).
        let mut overrides = vec![
            "-c".into(),
            launch::codex_pane_override(pane)?,
            "-c".into(),
            format!(
                "shell_environment_policy.set.HERDR_SESSION={}",
                serde_json::to_string(session.context("Codex session")?)?
            ),
        ];
        overrides.extend(args);
        args = overrides;
    }
    Ok(args)
}
/// The command PCTL reports to Herdr as a session's resume command: the harness, then the stored
/// argv's options with this conversation's selector, exactly as PCTL itself starts it. Herdr's own
/// resume otherwise runs only `<harness> --resume ID` and drops model and effort.
fn resume_argv(
    client: &Client,
    kind: Kind,
    argv: &[String],
    conversation: &str,
    pane: &str,
) -> Result<Vec<String>> {
    let session = (kind == Kind::Codex)
        .then(|| client.session())
        .transpose()?;
    let mut resume = vec![kind.name().to_owned()];
    resume.extend(launch_args(
        kind,
        argv,
        Some(conversation),
        pane,
        session.as_deref(),
    )?);
    Ok(resume)
}
/// Reports `resume_argv` for the harness in `pane` under PCTL's own source, written to `server`
/// when one is given. Herdr's 0.9.5 integrations send no resume command, so this one is used.
/// Herdr accepts it only once the harness runs in the pane (`resume_not_accepted` before, about
/// half a second after the start), so that refusal is retried for up to 15 s.
fn report_resume(
    client: &Client,
    server: Option<&client::Server>,
    kind: Kind,
    argv: &[String],
    conversation: &str,
    pane: &str,
) -> Result<()> {
    let resume = resume_argv(client, kind, argv, conversation, pane)?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let seq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let params = json!({"pane_id":pane,"source":"pctl","agent":kind.name(),
            "agent_session_id":conversation,"resume_argv":resume,"seq":u64::try_from(seq).unwrap_or(u64::MAX)});
        let sent = match server {
            Some(server) => client.rpc_at(server, "pane.report_agent_session", params),
            None => client.rpc("pane.report_agent_session", params),
        };
        match sent {
            Err(e)
                if e.downcast_ref::<ApiError>()
                    .is_some_and(|e| e.code == "resume_not_accepted")
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(200));
            }
            other => return other.map(drop),
        }
    }
}
/// What runs in a pane against a session's stored options.
enum Argv {
    /// A process runs the stored options (model, effort, every other option; selectors aside).
    Matches,
    /// Something besides the shell runs, without them: every foreground argv.
    Other(Vec<Vec<String>>),
    /// Only the shell, or the pane is not up yet (Herdr lists a resumed agent before its process).
    NotRunning,
}
fn argv_mismatch(client: &Client, kind: Kind, argv: &[String], pane: &str) -> Result<Argv> {
    let session = (kind == Kind::Codex)
        .then(|| client.session())
        .transpose()?;
    let expected = without_selector(
        kind,
        &launch_args(kind, argv, None, pane, session.as_deref())?,
    );
    let info = match client.rpc("pane.process_info", json!({"pane_id":pane})) {
        Ok(info) => info,
        Err(e) if e.downcast_ref::<ApiError>().is_some() => return Ok(Argv::NotRunning),
        Err(e) => return Err(e),
    };
    let info = &info["process_info"];
    let front = info["foreground_processes"]
        .as_array()
        .context("missing Herdr foreground processes")?;
    if front.iter().all(|p| p["pid"] == info["shell_pid"]) {
        return Ok(Argv::NotRunning);
    }
    let running: Vec<Vec<String>> = front
        .iter()
        .filter_map(|p| serde_json::from_value(p["argv"].clone()).ok())
        .collect();
    let matches = |found: &Vec<String>| {
        (1..=found.len()).any(|start| without_selector(kind, &found[start..]) == expected)
    };
    Ok(if running.iter().any(matches) {
        Argv::Matches
    } else {
        Argv::Other(running)
    })
}
/// `args` (after the executable) without any resume, continue or session selector, keeping every
/// other option (model, policy, `-c key=value`).
fn without_selector(kind: Kind, args: &[String]) -> Vec<String> {
    let id = |v: &str| {
        !v.starts_with('-')
            && !v.is_empty()
            && v.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    };
    let (with_value, optional_value, bare): (&[&str], &[&str], &[&str]) = match kind {
        Kind::Claude => (
            &["--session-id"],
            &["-r", "--resume"],
            &["-c", "--continue"],
        ),
        Kind::Opencode => (&["-s", "--session"], &[], &["-c", "--continue"]),
        Kind::Codex => (&[], &[], &[]),
    };
    let mut out = Vec::new();
    let mut positional = false;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if kind == Kind::Codex {
            // The `resume` subcommand: the first word that is not an option or an option's value.
            let after_value = i > 0 && claim::CODEX_VALUED.contains(&args[i - 1].as_str());
            if arg == "resume" && !after_value && !positional {
                i += 1;
                while i < args.len()
                    && (id(&args[i]) || matches!(args[i].as_str(), "--last" | "--all"))
                {
                    i += 1;
                }
                positional = true;
                continue;
            }
            positional |= !after_value && !arg.starts_with('-');
            out.push(args[i].clone());
            i += 1;
            continue;
        }
        if with_value.contains(&flag) || optional_value.contains(&flag) || bare.contains(&flag) {
            let inline = arg.contains('=');
            i += 1;
            if !inline
                && i < args.len()
                && (with_value.contains(&flag) || (optional_value.contains(&flag) && id(&args[i])))
            {
                i += 1;
            }
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
}
fn role(name: &str) -> Result<&str> {
    crate::validate_name(name)?;
    ensure!(
        name.len() <= 32
            && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            && name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_')),
        "Herdr name must match [a-z][a-z0-9_-]{{0,31}}"
    );
    let (short, role) = name
        .rsplit_once('-')
        .context("session name must be <short>-<role>")?;
    ensure!(
        !short.is_empty() && !role.is_empty() && role.bytes().all(|c| c.is_ascii_alphanumeric()),
        "session name must be <short>-<role>, with a one-word role"
    );
    Ok(role)
}

impl Sessions {
    pub fn list_if_running() -> Result<Vec<Value>> {
        let sessions = Self::from_env()?;
        let roster = sessions.log.read()?;
        let agents: Vec<_> = sessions
            .client
            .live_agents()?
            .into_iter()
            .filter(|a| a["agent"].as_str().is_some() || a["launch_pending"] == true)
            .collect();
        let mut rows = join(&roster, &agents)?;
        for row in &mut rows {
            row["runtime"] = json!("herdr");
            row["project_main"] = json!(
                row["project"]
                    .as_str()
                    .and_then(|p| inbox::main(&roster, p))
                    .is_some_and(|name| row["name"] == name)
            );
        }
        Ok(rows)
    }
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            client: Client::from_env()?,
            log: Log::new(roster::path()?),
        })
    }
    fn agents(&self) -> Result<Vec<Value>> {
        self.client.rpc("agent.list", json!({}))?["agents"]
            .as_array()
            .cloned()
            .context("missing Herdr agents")
    }
    fn caller(&self, agents: &[Value]) -> Result<String> {
        actor::caller(agents)
    }
    fn is_shell(&self, agent: &Value) -> Result<bool> {
        if !agent["agent"].is_null() || agent["launch_pending"] == true {
            return Ok(false);
        }
        let pane = field(agent, "pane_id")?;
        let process = self
            .client
            .rpc("pane.process_info", json!({"pane_id":pane}))?;
        let process = &process["process_info"];
        let shell = process["shell_pid"].as_u64().filter(|pid| *pid > 0);
        if shell.is_none() || shell != process["foreground_process_group_id"].as_u64() {
            return Ok(false);
        }
        let current = self.client.rpc("pane.get", json!({"pane_id":pane}))?;
        let current = &current["pane"];
        ensure!(
            current["terminal_id"] == agent["terminal_id"] && current["agent"].is_null(),
            "occupant changed while confirming the shell"
        );
        Ok(true)
    }
    pub fn startup(&self) -> Result<Value> {
        self.hook(true)
    }
    pub fn main(
        &self,
        project: &str,
        name: Option<&str>,
        predecessor_conversation: Option<&str>,
        predecessor_memory: Option<&Path>,
    ) -> Result<Value> {
        let (roster, agents) = self.reconcile()?;
        let current = roster.mains.get(project).cloned().or_else(|| {
            roster
                .entries
                .values()
                .find(|e| e.project == project && e.role == "main" && e.closed.is_none())
                .map(|e| e.name.clone())
        });
        let Some(name) = name else {
            return Ok(json!({"project":project,"main":current}));
        };
        let entry = roster
            .entries
            .get(name)
            .context("main must be a registered session")?;
        ensure!(
            entry.project == project
                && entry.closed.is_none()
                && !roster.problems.contains_key(name),
            "main must be an eligible session of this project"
        );
        let by = self.caller(&agents)?;
        if let Some(current) = &current {
            let live = agents.iter().any(|a| a["name"] == *current);
            ensure!(
                !live || by == "person" || by == *current,
                "only the current main may hand over while it is live"
            );
        }
        if current.as_deref() == Some(name) {
            return Ok(json!({"project":project,"main":name}));
        }
        if let Some(path) = predecessor_memory {
            ensure!(
                path.is_absolute() && !path.to_string_lossy().chars().any(char::is_control),
                "predecessor memory must be an absolute path without control characters"
            );
        }
        ensure!(
            predecessor_conversation
                .is_none_or(|c| !c.is_empty() && !c.chars().any(char::is_control)),
            "invalid predecessor conversation"
        );
        let handover = ledger::Handover {
            id: uuid::Uuid::new_v4().to_string(),
            predecessor: current.clone(),
            conversation: predecessor_conversation.map(str::to_owned).or_else(|| {
                current
                    .as_ref()
                    .and_then(|name| roster.entries.get(name))
                    .and_then(|e| e.conversation.clone())
            }),
            memory: predecessor_memory.map(Path::to_path_buf),
            told: false,
        };
        self.log.lock()?.append(&Event::Main {
            handover: Some(handover),
            t: now(),
            project: project.into(),
            name: name.into(),
        })?;
        self.reconcile()?;
        Ok(json!({"project":project,"main":name}))
    }
    pub fn list(&self) -> Result<Vec<Value>> {
        let (roster, agents) = self.reconcile()?;
        join(&roster, &agents)
    }
    pub fn get(&self, name: &str) -> Result<Value> {
        self.list()?
            .into_iter()
            .find(|row| row["name"] == name)
            .context("unknown session")
    }
    pub fn whoami(&self) -> Result<Value> {
        let (roster, agents) = self.reconcile()?;
        let pane = std::env::var("HERDR_PANE_ID").context("HERDR_PANE_ID is unset")?;
        let agent = agents
            .iter()
            .find(|a| a["pane_id"] == pane)
            .context("caller pane has no live agent")?;
        let name = field(agent, "name")?;
        ensure!(
            roster.entries.get(name).is_some_and(|e| e.closed.is_none()),
            "caller is unmanaged"
        );
        join(&roster, &agents)?
            .into_iter()
            .find(|row| row["name"] == name)
            .context("caller is not in roster")
    }
    pub fn add(&self, add: Add<'_>) -> Result<Value> {
        ensure!(
            (1..=86400).contains(&add.start_timeout_s),
            "start-timeout must be 1..86400 seconds"
        );
        let role = role(add.name)?;
        let _admission = projects::name_lock(add.name)?;
        let kind = kind(add.argv)?;
        if let Some(c) = add.conversation {
            ensure!(
                !c.is_empty() && !c.chars().any(char::is_control),
                "invalid conversation"
            );
        }
        let session = (kind == Kind::Codex)
            .then(|| self.client.session())
            .transpose()?;
        ensure!(
            add.argv.iter().all(|a| !a.contains('\0')),
            "argv contains NUL"
        );
        let cwd = std::fs::canonicalize(add.cwd).context("session cwd")?;
        ensure!(cwd.is_dir(), "cwd is not a directory");
        let root = std::fs::canonicalize(add.root).context("project root")?;
        let project = add
            .project
            .map(str::to_owned)
            .or_else(|| root.file_name().and_then(|n| n.to_str()).map(str::to_owned))
            .context("project root has no folder name; pass --project")?;
        crate::validate_name(&project)?;
        let brief = add
            .brief
            .map(|p| {
                if p.is_absolute() {
                    p.to_owned()
                } else {
                    cwd.join(p)
                }
            })
            .map(std::fs::canonicalize)
            .transpose()
            .context("brief file")?;
        if let Some(brief) = &brief {
            ensure!(brief.is_file(), "brief is not a file");
        }
        // The conversation this start runs on, from --conversation or the argv's own selector.
        let conversation = claim::conversation(
            claim::Runtime::Herdr,
            kind.name(),
            add.argv.get(1..).unwrap_or_default(),
            add.conversation,
        )?;
        // The harness argv; Codex's pane override is filled by the launch inside the new pane.
        let mut launch = vec![kind.name().to_owned()];
        launch.extend(launch_args(
            kind,
            add.argv,
            conversation.as_deref(),
            "",
            session.as_deref(),
        )?);
        let codex_pane = (kind == Kind::Codex).then_some(2);
        // One writer per conversation, held until the start is in the ledger; under the claim a
        // conversation a live session or process already holds is refused, on either runtime.
        let range = 1..launch.len();
        let admitted = claim::admit(
            claim::On::Herdr(&self.client),
            kind.name(),
            launch,
            range,
            conversation.as_deref(),
            &mut Default::default(),
        )?;
        let (_, agents) = self.reconcile()?;
        let by = self.caller(&agents)?;
        // This host log also serializes workspace lookup/create and duplicate-name admission.
        let mut log = self.log.lock()?;
        let roster = log.read()?;
        ensure!(
            !projects::registry()?["agents"]
                .as_array()
                .is_some_and(|agents| agents.iter().any(|a| a["name"] == add.name)),
            "session name already registered on tmux"
        );
        let root = projects::resolve(&roster, &project, &cwd, add.project_root)?;
        ensure!(
            roster
                .entries
                .get(add.name)
                .is_none_or(|e| e.closed.is_some()),
            "session already registered"
        );
        ensure!(
            !self.agents()?.iter().any(|a| a["name"] == add.name),
            "Herdr name already in use"
        );
        // One server lifetime for the whole start: the create and everything after it.
        let server = self.client.server()?;
        let at = |method: &str, params: Value| self.client.rpc_at(&server, method, params);
        let workspaces = at("workspace.list", json!({}))?;
        let found: Vec<_> = workspaces["workspaces"]
            .as_array()
            .context("missing Herdr workspaces")?
            .iter()
            .filter(|w| w["label"] == project)
            .collect();
        ensure!(
            found.len() <= 1,
            "ambiguous Herdr workspace label {project}"
        );
        let start = |create| launch::start(&self.client, &server, create, &admitted, codex_pane);
        let tab = if let Some(workspace) = found.first() {
            start(launch::Create::Tab {
                workspace: field(workspace, "workspace_id")?,
                label: role,
                cwd: &cwd,
                focus: false,
            })?
        } else {
            // Created with the launch: its first tab's root pane is the harness, so no shell tab
            // exists that a person could use and PCTL would have to close.
            start(launch::Create::Workspace {
                label: &project,
                cwd: &cwd,
                focus: false,
            })?
        };
        let pane = field(&tab["root_pane"], "pane_id")?.to_owned();
        let terminal = field(&tab["root_pane"], "terminal_id")?.to_owned();
        let retained = format!(
            "start failed; tab {} and pane {pane} were retained; inspect before retrying; to close the pane explicitly: `{}`",
            field(&tab["tab"], "tab_id")?,
            restore::close_command(&pane)
        );
        (|| -> Result<Value> {
            if found.is_empty() {
                at(
                    "tab.rename",
                    json!({"tab_id":field(&tab["tab"],"tab_id")?,"label":role}),
                )?;
            }
            projects::record(&mut log, &roster, &project, &root, None)?;
            drop(log);
            if role == "main" {
                at(
                    "tab.move",
                    json!({"tab_id":field(&tab["tab"],"tab_id")?,"insert_index":0}),
                )?;
            }
            // The harness is the pane's first program; Herdr detects it and PCTL names it.
            let deadline = Instant::now() + Duration::from_secs(add.start_timeout_s);
            let appeared = launch::came_up(
                &self.client,
                &server,
                &pane,
                &terminal,
                kind.name(),
                deadline,
            )? == launch::Came::Up;
            if !appeared {
                bail!(
                    "the harness did not start in pane {pane} within {}s (is Herdr's default_shell PCTL's launch shell, and was the config reloaded? `pctl herdr check`)",
                    add.start_timeout_s
                );
            }
            at("agent.rename", json!({"target":pane,"name":add.name}))?;
            let current = at("agent.get", json!({"target":pane}))?;
            ensure!(
                current["agent"]["name"] == add.name
                    && current["agent"]["terminal_id"] == terminal.as_str(),
                "agent rename did not establish its name; inspect pane {pane}"
            );
            if let Some(c) = admitted.conversation() {
                report_resume(&self.client, Some(&server), kind, add.argv, c, &pane)?;
            }
            self.log.lock()?.append(&Event::Started {
                t: now(),
                name: add.name.into(),
                project,
                role: role.into(),
                kind,
                argv: add.argv.to_vec(),
                cwd,
                by: by.clone(),
                brief,
                created: Some(roster::CreatedTab {
                    tab: field(&tab["tab"], "tab_id")?.into(),
                    pane: pane.clone(),
                    terminal: terminal.clone(),
                    expires: now() + 30,
                }),
                appeared: true,
                conversation: admitted.conversation().map(str::to_owned),
            })?;
            at("pane.rename", json!({"pane_id":pane,"label":add.name}))?;
            self.reconcile()?;
            let deadline = Instant::now() + Duration::from_secs(30);
            let result = loop {
                let current = at("agent.get", json!({"target":pane}))?;
                let agent = &current["agent"];
                ensure!(
                    agent["name"] == add.name && agent["terminal_id"] == terminal.as_str(),
                    "started agent lost its name or pane; inspect before retrying"
                );
                if self.is_shell(agent)? {
                    bail!("harness returned to its shell within the startup deadline");
                }
                if agent["agent_status"] == "blocked" {
                    break "started-blocked";
                }
                if matches!(agent["agent_status"].as_str(), Some("idle" | "done"))
                    && agent["interactive_ready"] != false
                {
                    break "started";
                }
                if Instant::now() >= deadline {
                    break "started-pending";
                }
                std::thread::sleep(Duration::from_millis(50));
            };
            let mut row = self.get(add.name)?;
            row["result"] = json!(result);
            Ok(row)
        })()
        .context(retained)
    }
    pub fn read(&self, name: &str, lines: usize) -> Result<String> {
        ensure!((1..=100000).contains(&lines), "lines must be 1..100000");
        let row = self.get(name)?;
        let pane = field(&row, "pane")?;
        let read = self.client.rpc("agent.read", json!({"target":pane,"source":"recent_unwrapped","lines":lines,"format":"text","strip_ansi":true}))?;
        self.reconcile()?;
        read["read"]["text"]
            .as_str()
            .map(str::to_owned)
            .context("missing Herdr read text")
    }
    pub fn wait(&self, name: &str, until: &[String], timeout_ms: u64) -> Result<Value> {
        ensure!(
            timeout_ms > 0 && timeout_ms <= 86400000,
            "timeout must be 1..86400000 ms"
        );
        let row = self.get(name)?;
        let pane = field(&row, "pane")?;
        let until = if until.is_empty() {
            vec!["idle".into()]
        } else {
            until.to_vec()
        };
        self.client.call(
            "agent.wait",
            json!({"target":pane,"until":until,"timeout_ms":timeout_ms}),
            Duration::from_millis(timeout_ms).saturating_add(Duration::from_secs(5)),
        )?;
        self.get(name)
    }
    pub fn close(
        &self,
        name: &str,
        outcome: Outcome,
        note: Option<String>,
        force: bool,
    ) -> Result<Value> {
        ensure!(
            note.as_ref().is_none_or(|n| n.len() <= 500),
            "note exceeds 500 bytes"
        );
        // Restore holds this lock from its roster read to its launch: a close waits for it and
        // then closes what is there, so no launch ever lands behind a closed row.
        let _admission = projects::name_lock_wait(name)?;
        let (reconciled, _) = self.reconcile()?;
        ensure!(
            !reconciled.problems.contains_key(name),
            "session has an ownership problem; inspect its row before closing"
        );
        let mut log = self.log.lock()?;
        let roster = log.read()?;
        let agents = self.agents()?;
        let entry = roster.entries.get(name).filter(|e| e.closed.is_none());
        if (roster.entries.get(name).is_some_and(|e| e.closed.is_some())
            || roster.closed_unmanaged.contains_key(name))
            && !agents.iter().any(|a| a["name"] == name)
        {
            drop(log);
            return self.get(name);
        }
        ensure!(
            entry.is_some() || force,
            "unmanaged session; --force is required"
        );
        let by = self.caller(&agents)?;
        let mut native = entry.and_then(|e| e.conversation.clone());
        if let Some(listed) = agents.iter().find(|a| a["name"] == name) {
            let already_shell = self.is_shell(listed)?;
            let current = if already_shell {
                json!({"agent":listed})
            } else {
                self.client
                    .rpc("agent.get", json!({"target":field(listed,"pane_id")?}))?
            };
            let agent = &current["agent"];
            ensure!(
                agent["terminal_id"] == listed["terminal_id"] && agent["name"] == name,
                "occupant changed before close"
            );

            let pane = field(agent, "pane_id")?;
            let tab = field(agent, "tab_id")?;
            let panes = self.client.rpc("pane.list", json!({}))?;
            ensure!(
                panes["panes"]
                    .as_array()
                    .context("missing Herdr panes")?
                    .iter()
                    .filter(|p| p["tab_id"] == tab)
                    .count()
                    == 1,
                "session tab contains other panes; close them explicitly in Herdr first"
            );
            if !already_shell {
                let kind = Kind::ALL
                    .into_iter()
                    .find(|k| agent["agent"] == k.name())
                    .context("unsupported harness")?;
                let raw = self.client.rpc(
                    "agent.read",
                    json!({"target":pane,"source":"visible","format":"ansi","strip_ansi":false}),
                )?;
                ensure!(
                    matches!(agent["agent_status"].as_str(), Some("idle" | "done"))
                        && agent["launch_pending"] != true,
                    "agent is not ready for native quit"
                );
                crate::tell::ensure_empty_composer(
                    kind.name(),
                    raw["read"]["text"]
                        .as_str()
                        .context("missing Herdr read text")?,
                )?;
                let process = self
                    .client
                    .rpc("pane.process_info", json!({"pane_id":pane}))?;
                let process = &process["process_info"];
                ensure!(
                    process["foreground_process_group_id"].as_u64().is_some()
                        && process["foreground_processes"]
                            .as_array()
                            .is_some_and(|p| !p.is_empty()),
                    "foreground occupant is unknown"
                );
                let current = self.client.rpc("agent.get", json!({"target":pane}))?;
                ensure!(
                    same_occupant(agent, &current["agent"]),
                    "occupant changed before native quit"
                );
                let raw = self.client.rpc(
                    "agent.read",
                    json!({"target":pane,"source":"visible","format":"ansi","strip_ansi":false}),
                )?;
                crate::tell::ensure_empty_composer(
                    kind.name(),
                    raw["read"]["text"]
                        .as_str()
                        .context("missing Herdr read text")?,
                )?;
                let current_process = self
                    .client
                    .rpc("pane.process_info", json!({"pane_id":pane}))?;
                ensure!(
                    current_process["process_info"]["foreground_process_group_id"]
                        == process["foreground_process_group_id"]
                        && current_process["process_info"]["foreground_processes"]
                            == process["foreground_processes"],
                    "foreground changed before native quit"
                );
                native = conversation(agent).map(str::to_owned).or(native);
                self.client
                    .rpc("agent.prompt", json!({"target":pane,"text":kind.quit()}))?;
                let deadline = Instant::now() + Duration::from_secs(20);
                loop {
                    let live = self.agents()?;
                    ensure!(
                        !live
                            .iter()
                            .any(|a| a["name"] == name && a["terminal_id"] != agent["terminal_id"]),
                        "name was claimed by a replacement; tab retained"
                    );
                    if !live.iter().any(|a| a["pane_id"] == pane) {
                        break;
                    }
                    if let Some(released) = live.iter().find(|a| a["pane_id"] == pane)
                        && self.is_shell(released)?
                    {
                        break;
                    }
                    ensure!(
                        Instant::now() < deadline,
                        "native quit not settled; tab retained; do not replay"
                    );
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            let panes = self.client.rpc("pane.list", json!({}))?;
            let panes: Vec<_> = panes["panes"]
                .as_array()
                .context("missing Herdr panes")?
                .iter()
                .filter(|p| p["tab_id"] == tab)
                .collect();
            ensure!(
                panes.len() == 1 && panes[0]["terminal_id"] == agent["terminal_id"],
                "tab changed after native quit; tab retained"
            );
            let shell = self
                .client
                .rpc("pane.process_info", json!({"pane_id":pane}))?;
            let shell = &shell["process_info"];
            ensure!(
                shell["shell_pid"].as_u64().is_some_and(|pid| pid > 0)
                    && shell["shell_pid"] == shell["foreground_process_group_id"],
                "foreground changed after native quit; tab retained"
            );
            self.client.rpc("tab.close", json!({"tab_id":tab}))?;
            match self.client.rpc("agent.get", json!({"target":name})) {
                Err(error)
                    if error
                        .downcast_ref::<ApiError>()
                        .is_some_and(|e| e.code == "agent_not_found") => {}
                Err(error) => {
                    return Err(error.context("tab closed but name release could not be verified"));
                }
                Ok(_) => bail!("tab closed but Herdr name is still held; inspect before retrying"),
            }
        } else {
            ensure!(entry.is_some(), "unknown session");
        }
        log.append(&Event::Closed {
            t: now(),
            name: name.into(),
            outcome,
            note,
            by,
            conversation: native,
        })?;
        drop(log);
        self.get(name)
    }
}
fn same_occupant(a: &Value, b: &Value) -> bool {
    ["terminal_id", "pane_id", "name", "agent", "agent_session"]
        .iter()
        .all(|key| a[*key] == b[*key])
        && matches!(b["agent_status"].as_str(), Some("idle" | "done"))
        && b["launch_pending"] != true
}
fn join(roster: &Roster, agents: &[Value]) -> Result<Vec<Value>> {
    let mut used = BTreeSet::new();
    let mut rows = Vec::new();
    for entry in roster.entries.values() {
        let mut row = json!({"name":entry.name,"project":entry.project,"role":entry.role,"harness":entry.kind.name(),"cwd":entry.cwd,"managed":true});
        if let Some(c) = &entry.conversation {
            row["conversation"] = json!(c);
        }
        if entry.asked.is_some() && entry.asked != entry.conversation {
            row["conversation_asked"] = json!(entry.asked);
        }
        if let Some(problem) = roster.problems.get(&entry.name) {
            row["problem"] = json!(problem);
            rows.push(row);
            continue;
        }
        let session = if let Some(outcome) = entry.closed {
            Session::Closed { outcome }
        } else if let Some(agent) = agents.iter().find(|a| a["name"] == entry.name) {
            row["workspace"] = agent["workspace_id"].clone();
            row["tab"] = agent["tab_id"].clone();
            used.insert(agent["pane_id"].clone().to_string());
            Session::Live {
                pane: field(agent, "pane_id")?,
                status: field(agent, "agent_status")?,
            }
        } else {
            Session::Resting {
                conversation: entry.conversation.as_deref(),
            }
        };
        let state = serde_json::to_value(session)?;
        row.as_object_mut()
            .context("session row")?
            .extend(state.as_object().context("session state")?.clone());
        rows.push(row);
    }
    for agent in agents
        .iter()
        .filter(|a| !used.contains(&a["pane_id"].to_string()))
    {
        let mut row = json!({"name":agent["name"],"harness":agent["agent"],"status":agent["agent_status"],"state":"live","managed":false,"pane":agent["pane_id"]});
        if let Some(c) = conversation(agent) {
            row["conversation"] = json!(c);
        }
        if let Some(cwd) = agent.get("cwd").filter(|v| !v.is_null()) {
            row["cwd"] = cwd.clone();
        }
        rows.push(row);
    }
    for (name, (outcome, conversation)) in &roster.closed_unmanaged {
        let mut row = json!({"name":name,"state":"closed","outcome":outcome,"managed":false});
        if let Some(c) = conversation {
            row["conversation"] = json!(c);
        }
        rows.push(row);
    }
    Ok(rows)
}

fn super_guard(kind: &str, raw: &str) -> Result<()> {
    crate::tell::ensure_empty_composer(kind, raw)
}

#[cfg(test)]
mod tests {
    use super::{Kind, launch_args, role};
    #[test]
    fn a_saved_selector_gives_way_to_the_conversation() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let launch =
            |kind, v: &[&str]| launch_args(kind, &args(v), Some("A"), "w1:p1", Some("s")).unwrap();
        let codex = launch(
            Kind::Codex,
            &["codex", "-m", "gpt", "resume", "OLD", "--yolo"],
        );
        assert_eq!(
            codex.iter().filter(|a| *a == "resume").count(),
            1,
            "{codex:?}"
        );
        assert_eq!(&codex[4..], args(&["-m", "gpt", "--yolo", "resume", "A"]));
        let codex = launch(Kind::Codex, &["codex", "resume", "A"]);
        assert_eq!(&codex[4..], args(&["resume", "A"]));
        let codex = launch(Kind::Codex, &["codex", "-m", "resume", "resume", "--last"]);
        assert_eq!(&codex[4..], args(&["-m", "resume", "resume", "A"]));
        assert_eq!(
            launch(
                Kind::Claude,
                &[
                    "claude",
                    "--model",
                    "opus",
                    "--resume",
                    "OLD",
                    "-c",
                    "--session-id=X",
                    "-r"
                ]
            ),
            args(&["--model", "opus", "--resume", "A"])
        );
        assert_eq!(
            launch(
                Kind::Opencode,
                &[
                    "opencode",
                    "-m",
                    "x/y",
                    "-s",
                    "OLD",
                    "--continue",
                    "--session=Z"
                ]
            ),
            args(&["-m", "x/y", "--session", "A"])
        );
        // Without a conversation the saved command runs as it is.
        assert_eq!(
            launch_args(
                Kind::Claude,
                &args(&["claude", "--resume", "OLD"]),
                None,
                "p",
                None
            )
            .unwrap(),
            args(&["--resume", "OLD"])
        );
    }
    #[test]
    fn names_obey_herdr_and_role_rules() {
        assert_eq!(role("proj-worker").unwrap(), "worker");
        assert!(role(&format!("{}-work", "a".repeat(27))).is_ok());
        for name in [
            "Proj-worker",
            "1proj-worker",
            "proj",
            "proj-",
            "proj-역할",
            "a-worker-with-space ",
        ] {
            assert!(role(name).is_err(), "{name}");
        }
        assert!(role(&format!("{}-work", "a".repeat(28))).is_err());
    }
}
