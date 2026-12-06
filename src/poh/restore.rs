//! `pctl session restore` and `restart` on Herdr: a resting session starts again on its own
//! conversation, under its own name, once, in its own place.
//!
//! Native first. Herdr resumes by itself every pane whose harness reported a conversation, in that
//! pane, and lists the agent at once. Restore then only waits, at most `NATIVE_WAIT`, for that
//! harness to show its conversation and checks it against the roster. PCTL starts a harness itself
//! only when Herdr lists none under the name (no session report, a legacy row, native resume off).
//! Herdr keeps no names across a restart and Codex reports nothing before its first turn, so first
//! unnamed harnesses of the session's kind are identified without a turn. Only matching pending
//! native resumes are waited on (`claim::unnamed`, one shared `IDENTIFY_WAIT` budget): one is
//! adopted, two are `duplicate`, a pending resume that stays unidentified is refused. A plain
//! unidentified person harness is outside PCTL. `admit` checks native resumes across workspaces. What the
//! wait learns only accumulates: a pane identified once stays identified, through a lapse in
//! Herdr's listing and into admit's check under the claim, while the process that showed it lives.
//!
//! Admission is a lock, never a check alone: the session's name lock (close takes it too) and then
//! `super::claim::admit`, the door every start on both runtimes goes through, are held, and under
//! them a live holder of the conversation is refused by name.
//!
//! One server lifetime per transaction. Herdr answers one request per connection and keeps pane and
//! tab ids through a restart, so every read that authorizes a change and every change (split, label,
//! start, close) goes to the lifetime recorded at the transaction's first read (`Client::call_at`).
//! Any other answer, or a dropped connection, stops the transaction where it is: nothing more is
//! touched and the row is `interrupted` with the placement to inspect.
//!
//! Beside the old pane. The fallback start splits the session's old pane (the one Herdr's stale
//! record names this conversation on) in its own tab with a launch ticket (`super::launch`), so the
//! harness is the new pane's first program and nothing is typed, then confirms the conversation and
//! the running options. The old pane is never closed: Herdr cannot stop input to it, so a job
//! started there after any check would end with the close. It is listed with its close command.
//! Without such a pane the harness starts in a new tab, or, when the project has no workspace, as
//! the first pane of a workspace created with the launch: no spare shell tab is made or closed.
use super::claim::{IDENTIFY_WAIT, Identified, Scope};
use super::{
    ApiError, Argv, Event, Kind, Sessions, argv_mismatch, client::Server, conversation, field,
    launch, launch_args, now, projects, report_resume, roster::Entry,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// How long restore waits for Herdr's own resume of a listed session to show its conversation.
pub const NATIVE_WAIT: Duration = IDENTIFY_WAIT;
/// Why restore leaves the session's old pane in place.
const OLD_PANE_KEPT: &str = "PCTL never closes the old pane: Herdr cannot stop input to it, so a job started there after any check would end with the close; close it yourself once you have checked it";
/// How long restore waits for Herdr to detect the harness its create launched.
const START_WAIT: Duration = Duration::from_secs(40);
pub struct RestoreOutcome {
    pub rows: Vec<Value>,
    pub failed: bool,
}

/// The transaction stopped where it was: a restart, a dropped connection or a person's input.
#[derive(Debug)]
struct Interrupted(String);
impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Interrupted {}

/// What a transaction has created or found so far, for the operator when it stops.
#[derive(Default)]
struct Placement {
    old_pane: Option<String>,
    tab: Option<String>,
    pane: Option<String>,
}
impl Placement {
    fn json(&self) -> Value {
        json!({"old_pane":self.old_pane,"tab":self.tab,"pane":self.pane})
    }
}

/// The session's old pane as the transaction read it.
struct Home {
    pane: String,
    tab: String,
    /// The pane restart quit the harness in and waited for Herdr to drop its saved resume record.
    quit: bool,
}

impl Sessions {
    /// One JSON object per session: restored, already_live, closed, conversation_mismatch,
    /// argv_mismatch, interrupted, refused (with reason) or error.
    pub fn restore(&self, names: &[String], keep_leftovers: bool) -> Result<RestoreOutcome> {
        let names = if names.is_empty() {
            let (roster, _) = self.reconcile()?;
            roster
                .entries
                .values()
                .filter(|e| e.closed.is_none())
                .map(|e| e.name.clone())
                .collect()
        } else {
            names.to_vec()
        };
        let identify_deadline = Instant::now() + IDENTIFY_WAIT;
        let rows: Vec<Value> = names
            .iter()
            .map(|name| {
                self.restore_one(name, false, keep_leftovers, identify_deadline)
                    .unwrap_or_else(
                        |e| json!({"name":name,"result":"error","reason":format!("{e:#}")}),
                    )
            })
            .collect();
        let failed = rows.iter().any(|r| {
            matches!(
                r["result"].as_str(),
                Some(
                    "refused"
                        | "error"
                        | "conversation_mismatch"
                        | "argv_mismatch"
                        | "unverified"
                        | "duplicate"
                        | "interrupted"
                )
            )
        });
        Ok(RestoreOutcome { rows, failed })
    }
    /// Quits an idle live session natively, then restores it; a resting session is restored.
    pub fn restart(&self, name: &str) -> Result<Value> {
        self.restore_one(name, true, false, Instant::now() + IDENTIFY_WAIT)
    }
    fn restore_one(
        &self,
        name: &str,
        restart: bool,
        keep_leftovers: bool,
        identify_deadline: Instant,
    ) -> Result<Value> {
        let _admission = projects::name_lock_wait(name)?;
        // The lifetime every read that authorizes a change, and every change, is bound to.
        let server = self.client.server()?;
        let mut placement = Placement::default();
        match self.restore_in(
            name,
            restart,
            keep_leftovers,
            &server,
            &mut placement,
            identify_deadline,
        ) {
            Err(error)
                if error
                    .downcast_ref::<super::claim::RecordsUnavailable>()
                    .is_some() =>
            {
                Ok(json!({"name":name,"result":"refused","reason":format!("{error:#}")}))
            }
            Err(error) if error.downcast_ref::<Interrupted>().is_some() => Ok(json!({
                "name":name,"result":"interrupted","reason":format!("{error:#}"),
                "placement":placement.json(),
                "inspect":"nothing more was touched; inspect the placement before running restore again",
            })),
            other => other,
        }
    }
    /// One request to the transaction's lifetime. A refusal from Herdr stays an `ApiError`;
    /// anything else (another lifetime, a dropped or unanswered connection) is `Interrupted`.
    fn at(&self, server: &Server, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        self.client
            .call_at(server, method, params, timeout)
            .map_err(|e| {
                if e.downcast_ref::<ApiError>().is_some() {
                    e
                } else {
                    Interrupted(format!("{method}: {e:#}")).into()
                }
            })
    }
    fn rpc_at(&self, server: &Server, method: &str, params: Value) -> Result<Value> {
        self.at(server, method, params, Duration::from_secs(15))
    }
    /// A refusal from Herdr stays an `ApiError`; anything else is `Interrupted`.
    fn interrupted(&self, e: anyhow::Error, method: &str) -> anyhow::Error {
        if e.downcast_ref::<ApiError>().is_some() {
            e
        } else {
            Interrupted(format!("{method}: {e:#}")).into()
        }
    }
    /// `launch::start` in the transaction's lifetime, with its errors as `at` gives them.
    fn start_at(
        &self,
        server: &Server,
        create: launch::Create<'_>,
        admitted: &super::claim::Admitted,
        codex_pane: Option<usize>,
    ) -> Result<Value> {
        launch::start(&self.client, server, create, admitted, codex_pane)
            .map_err(|e| self.interrupted(e, "create"))
    }
    fn restore_in(
        &self,
        name: &str,
        restart: bool,
        keep_leftovers: bool,
        server: &Server,
        placement: &mut Placement,
        identify_deadline: Instant,
    ) -> Result<Value> {
        let (roster, agents) = self.reconcile()?;
        let refused = |reason: String| json!({"name":name,"result":"refused","reason":reason});
        let Some(entry) = roster.entries.get(name) else {
            return Ok(refused("unknown session".into()));
        };
        if entry.closed.is_some() {
            return Ok(json!({"name":name,"result":"closed"}));
        }
        if let Some(problem) = roster.problems.get(name) {
            return Ok(refused(problem.clone()));
        }
        let mut to_quit = None;
        let mut quit_pane = None;
        let named = agents.iter().find(|a| a["name"] == name).cloned();
        // Herdr lists its native resumes at once but unnamed, and Codex shows no conversation
        // before its first turn. Before PCTL adopts one or starts its own, every unnamed harness of
        // this kind in the project's workspace is identified, by means that need no turn; one it
        // cannot identify within IDENTIFY_WAIT is never guessed at.
        let mut adopted = None;
        let mut seen = Identified::until(identify_deadline);
        if (named.is_none() || restart)
            && let Some(conversation) = entry.conversation.as_deref().filter(|c| plain_id(c))
        {
            let workspace = self.project_workspace(&entry.project)?;
            let found = super::claim::unnamed(
                &self.client,
                entry.kind.name(),
                conversation,
                match &workspace {
                    Some(w) => Scope::Workspace(field(w, "workspace_id")?),
                    None => Scope::Nowhere,
                },
                identify_deadline,
                &mut seen,
            )?;
            if !found.recorded.is_empty() {
                return Ok(refused(super::claim::recorded_reason(&found.recorded)));
            }
            if !found.unknown.is_empty() {
                return Ok(unidentified(name, entry.kind, &found.unknown));
            }
            let mut panes: Vec<&str> = named
                .iter()
                .chain(&found.ours)
                .filter_map(|a| a["pane_id"].as_str())
                .collect();
            if panes.len() > 1 {
                panes.sort_unstable();
                return Ok(duplicate(name, conversation, &panes));
            }
            if let (None, [one]) = (&named, found.ours.as_slice()) {
                let Some(agent) = self.adopt(name, one, server, identify_deadline)? else {
                    return Ok(refused(format!(
                        "conversation {conversation} runs unnamed in pane {}, which restore could not name (the pane does not carry the session name, or Herdr did not list its harness within {}s); quit it there, then run restore again",
                        one["pane_id"].as_str().unwrap_or("?"),
                        IDENTIFY_WAIT.as_secs()
                    )));
                };
                adopted = Some(agent);
            }
        }
        if let Some(live) = named.as_ref().or(adopted.as_ref()) {
            if !restart {
                // None: the harness Herdr listed went away (it exited before it launched).
                if let Some(mut row) = self.native(name, entry, live, identify_deadline)? {
                    if adopted.is_some() {
                        row["adopted"] = json!(true);
                    }
                    return Ok(row);
                }
            } else {
                to_quit = Some(live);
            }
        }
        let Some(conversation) = entry.conversation.clone() else {
            return Ok(refused(format!(
                "no known conversation; close it (pctl session close {name} --outcome abandoned) and add it again, with --conversation if you know it"
            )));
        };
        if !plain_id(&conversation) {
            return Ok(refused(format!(
                "conversation {conversation:?} is not a plain id; refusing to pass it to the harness"
            )));
        }
        if let Err(e) = launch::ensure_ready(&self.client) {
            return Ok(refused(format!("{e:#}")));
        }
        let session = (entry.kind == Kind::Codex)
            .then(|| self.client.session())
            .transpose()?;
        let mut launch = vec![entry.kind.name().to_owned()];
        launch.extend(launch_args(
            entry.kind,
            &entry.argv,
            Some(&conversation),
            "",
            session.as_deref(),
        )?);
        let codex_pane = (entry.kind == Kind::Codex).then_some(2);
        // One writer per conversation: no other launcher (another name, the tmux side) starts on
        // it until this start is in the ledger, and the holder check runs under the claim, with
        // everything learned so far: a harness Herdr listed since, or one identified earlier whose
        // listing lapsed.
        let range = 1..launch.len();
        let on = match to_quit {
            Some(live) => super::claim::On::HerdrRestart {
                client: &self.client,
                live,
            },
            None => super::claim::On::Herdr(&self.client),
        };
        let admitted = match super::claim::admit(
            on,
            entry.kind.name(),
            launch,
            range,
            Some(&conversation),
            &mut seen,
        ) {
            Ok(admitted) => admitted,
            Err(e) if e.downcast_ref::<super::claim::Held>().is_some() => {
                return Ok(refused(format!("{e:#}")));
            }
            Err(e) => return Err(e),
        };
        if let Some(live) = to_quit {
            // Admission and its claim precede the destructive step. Only this exact occupant was
            // excepted; all other writers and pending records have already been checked.
            self.quit_to_shell(name, entry.kind, live, server)?;
            quit_pane = Some(field(live, "pane_id")?.to_owned());
            admitted
                .wait_retired(&self.client, server)
                .map_err(|e| Interrupted(format!("native quit: {e:#}")))?;
            // A person can still start a harness by hand while quit settles. Recheck without the
            // retiring exception, under the same claim; never launch beside that new writer.
            seen.deadline = Some(Instant::now() + IDENTIFY_WAIT);
            if let Err(e) = super::claim::admit(
                super::claim::On::Herdr(&self.client),
                entry.kind.name(),
                admitted.argv().to_vec(),
                1..admitted.argv().len(),
                Some(&conversation),
                &mut seen,
            ) {
                return Err(
                    Interrupted(format!("admission changed after native quit: {e:#}")).into(),
                );
            }
        }
        let panes = self.rpc_at(server, "pane.list", json!({}))?;
        let panes = panes["panes"].as_array().context("missing Herdr panes")?;
        let workspace = self.project_workspace(&entry.project)?;
        let candidates: Vec<&Value> = panes
            .iter()
            .filter(|p| {
                workspace
                    .as_ref()
                    .is_some_and(|w| p["workspace_id"] == w["workspace_id"])
                    && p["agent"].is_null()
                    && (p["label"] == name || conversation_of(p) == Some(conversation.as_str()))
            })
            .collect();
        // The old home: the pane Herdr's stale record names this conversation on, still carrying
        // the session name. Herdr's next native resume would relaunch into it.
        let quit = |p: &Value| quit_pane.as_deref().is_some_and(|q| p["pane_id"] == q);
        // Old panes PCTL left in place carry the same label and record: the pane it last started
        // the session in comes first, so each restore splits beside the latest one.
        let is_home = |p: &&&Value| {
            p["label"] == name && (quit(p) || conversation_of(p) == Some(conversation.as_str()))
        };
        let home = candidates
            .iter()
            .filter(is_home)
            .find(|p| entry.home.as_deref().is_some_and(|h| p["pane_id"] == h))
            .or_else(|| candidates.iter().find(is_home))
            .map(|p| -> Result<Home> {
                Ok(Home {
                    pane: field(p, "pane_id")?.to_owned(),
                    tab: field(p, "tab_id")?.to_owned(),
                    quit: quit(p),
                })
            })
            .transpose()?;
        let mut kept: Vec<Value> = candidates
            .iter()
            .filter(|p| {
                home.as_ref()
                    .is_none_or(|h| p["pane_id"] != h.pane.as_str())
            })
            .map(|p| {
                let why = if p["label"] != name {
                    "it does not carry the session name"
                } else if conversation_of(p) == Some(conversation.as_str()) {
                    "another old pane of this session; restore replaces one at a time"
                } else if conversation_of(p).is_some() {
                    "Herdr's record on it is not this conversation"
                } else {
                    "Herdr has no record of this conversation on it"
                };
                json!({"pane":p["pane_id"],"tab":p["tab_id"],"label":p["label"],"kept":why})
            })
            .collect();
        // With native resume on, Herdr's next restart resumes the conversation in every pane that
        // carries its record: a kept old pane would become a second writer, and Herdr 0.9.5 can
        // neither clear that record nor stop input before PCTL closes it. The person closes it.
        if let Some(home) = &home
            && !home.quit
            && launch::native_resume(&self.client)
        {
            return Ok(refused(format!(
                "Herdr's native resume is on and the old pane {} still carries this conversation, so the next Herdr restart would resume it there as well as in a new pane; close it when nothing of yours is there ({}) and run restore again",
                home.pane,
                close_command(&home.pane)
            )));
        }
        // The harness is the new pane's first program: nothing is typed into any shell.
        let (pane, tab, terminal) = if let Some(home) = &home {
            placement.old_pane = Some(home.pane.clone());
            placement.tab = Some(home.tab.clone());
            let split = self.start_at(
                server,
                launch::Create::Split {
                    target: &home.pane,
                    cwd: &entry.cwd,
                },
                &admitted,
                codex_pane,
            )?;
            (
                field(&split["pane"], "pane_id")?.to_owned(),
                home.tab.clone(),
                field(&split["pane"], "terminal_id")?.to_owned(),
            )
        } else {
            let created = self.restore_tab(entry, server, &admitted, codex_pane)?;
            (
                field(&created["root_pane"], "pane_id")?.to_owned(),
                field(&created["tab"], "tab_id")?.to_owned(),
                field(&created["root_pane"], "terminal_id")?.to_owned(),
            )
        };
        placement.pane = Some(pane.clone());
        placement.tab = Some(tab.clone());
        // Labelled at once: a restore that dies before its start leaves a pane the next run lists.
        self.rpc_at(server, "pane.rename", json!({"pane_id":pane,"label":name}))?;
        let came = super::launch::came_up(
            &self.client,
            server,
            &pane,
            &terminal,
            entry.kind.name(),
            Instant::now() + START_WAIT,
        )
        .map_err(|e| self.interrupted(e, "agent.get"))?;
        if came != super::launch::Came::Up {
            let why = if came == super::launch::Came::Fell {
                "exited before Herdr saw it"
            } else {
                "is in an unknown state (within 40 s Herdr showed neither the harness nor the person's shell back)"
            };
            // Never closed by PCTL, like the old pane: Herdr cannot stop input to it.
            bail!(
                "the harness {why} in pane {pane}; that pane and the old home are left as they are; close the new one when nothing of yours is there ({}) and run restore again",
                close_command(&pane)
            );
        }
        self.rpc_at(server, "agent.rename", json!({"target":pane,"name":name}))?;
        let current = self.rpc_at(server, "agent.get", json!({"target":pane}))?;
        ensure!(
            current["agent"]["terminal_id"] == terminal.as_str()
                && current["agent"]["name"] == name,
            "the rename did not establish the name in pane {pane}; inspect it"
        );
        // Herdr's next native resume runs this same command, not a bare resume.
        report_resume(
            &self.client,
            Some(server),
            entry.kind,
            &entry.argv,
            &conversation,
            &pane,
        )
        .map_err(|e| self.interrupted(e, "pane.report_agent_session"))?;
        self.log.lock()?.append(&Event::Restored {
            t: now(),
            name: name.into(),
            pane: pane.clone(),
            tab: tab.clone(),
            terminal: terminal.clone(),
            conversation: conversation.clone(),
            by: self.caller(&self.agents()?)?,
        })?;
        drop(admitted);
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut ready_at = None;
        let (status, reported) = loop {
            let agent = self.rpc_at(server, "agent.get", json!({"target":pane}))?;
            let agent = &agent["agent"];
            ensure!(
                agent["name"] == name,
                "restored agent lost its name; inspect pane {pane}"
            );
            let reported = super::native_conversation(&self.client, agent);
            if agent["agent_status"] == "blocked" {
                break ("blocked", reported);
            }
            if matches!(agent["agent_status"].as_str(), Some("idle" | "done"))
                && agent["interactive_ready"] != false
            {
                // A harness reports its conversation shortly after it is ready; wait a little
                // for it, so a resume into another conversation is reported here.
                let since = *ready_at.get_or_insert_with(Instant::now);
                if reported.is_some() || since.elapsed() >= Duration::from_secs(5) {
                    break ("ready", reported);
                }
            } else if Instant::now() >= deadline {
                break ("pending", reported);
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        // The live process, against the stored options (model, effort).
        let argv = argv_mismatch(&self.client, entry.kind, &entry.argv, &pane)
            .with_context(|| format!("argv of the harness in pane {pane}"))?;
        let result = match (&reported, &argv) {
            (Some(other), _) if *other != conversation => "conversation_mismatch",
            (_, Argv::Other(_)) => "argv_mismatch",
            _ => "restored",
        };
        // The old pane goes only once the new harness shows this conversation and runs the
        // stored options; otherwise it stays for the retry.
        let confirmed = status == "ready"
            && reported.as_deref() == Some(conversation.as_str())
            && matches!(argv, Argv::Matches);
        // The old pane is never closed by PCTL: Herdr 0.9.5 cannot stop input to a pane, so a job
        // a person starts there after any check would end with the close. It stays, named.
        if let Some(home) = &home {
            let why = if keep_leftovers {
                "--keep-leftovers".to_owned()
            } else {
                let mut why = OLD_PANE_KEPT.to_owned();
                if !confirmed {
                    why.push_str("; the restored harness has not yet shown this conversation with its stored options");
                }
                why
            };
            kept.push(json!({"pane":home.pane,"tab":home.tab,"label":name,"kept":why}));
        }
        for leftover in &mut kept {
            leftover["close"] = json!(close_command(leftover["pane"].as_str().unwrap_or("?")));
        }
        Ok(
            json!({"name":name,"result":result,"status":status,"pane":pane,"tab":tab,
            "conversation":conversation,"reported":reported,"leftovers":kept,"leftovers_closed":[],
            "siblings_unchanged":Value::Null}),
        )
    }
    /// Herdr's native resume of this session's conversation that came back without its name (Herdr
    /// 0.9.5 keeps no names across a restart), identified by `unnamed`. Adopted, by name through the
    /// API, only in a pane labelled with the session name; it is then verified as usual. Herdr may
    /// briefly not list it as a harness while its process starts: the rename waits for that until
    /// `deadline`.
    fn adopt(
        &self,
        name: &str,
        agent: &Value,
        server: &Server,
        deadline: Instant,
    ) -> Result<Option<Value>> {
        let pane = field(agent, "pane_id")?;
        loop {
            let current = self.rpc_at(server, "pane.get", json!({"pane_id":pane}))?;
            if current["pane"]["label"] != name
                || current["pane"]["terminal_id"] != agent["terminal_id"]
            {
                return Ok(None);
            }
            match self.rpc_at(server, "agent.rename", json!({"target":pane,"name":name})) {
                Ok(_) => break,
                Err(e)
                    if e.downcast_ref::<ApiError>().is_some_and(|e| {
                        matches!(e.code.as_str(), "agent_not_found" | "agent_launch_pending")
                    }) =>
                {
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(e) => return Err(e),
            }
        }
        let renamed = self.rpc_at(server, "agent.get", json!({"target":pane}))?;
        Ok((renamed["agent"]["name"] == name
            && renamed["agent"]["terminal_id"] == agent["terminal_id"])
            .then(|| renamed["agent"].clone()))
    }
    /// A session Herdr lists under its name: its own resume or a running harness. Waits, at most
    /// `NATIVE_WAIT`, until it has launched and shows its conversation, and checks that against the
    /// roster. PCTL starts nothing here.
    fn native(
        &self,
        name: &str,
        entry: &Entry,
        live: &Value,
        deadline: Instant,
    ) -> Result<Option<Value>> {
        let mut agent = live.clone();
        // Verified means both: the conversation it shows and the options its process runs. Blocked
        // or still launching changes neither, so restore keeps waiting for both until the deadline.
        let (reported, argv) = loop {
            let reported = super::native_conversation(&self.client, &agent);
            let launched = agent["launch_pending"] != true;
            let mut argv = None;
            if launched && let Some(pane) = agent["pane_id"].as_str() {
                match argv_mismatch(&self.client, entry.kind, &entry.argv, pane)
                    .with_context(|| format!("argv of the harness in pane {pane}"))?
                {
                    Argv::NotRunning => {}
                    found => argv = Some(found),
                }
            }
            let conversation_known = reported.is_some();
            if (conversation_known && argv.is_some()) || Instant::now() >= deadline {
                break (reported, argv);
            }
            std::thread::sleep(Duration::from_millis(100));
            agent = match self.client.rpc("agent.get", json!({"target":name})) {
                Ok(found) if found["agent"]["name"] == name => found["agent"].clone(),
                Err(e)
                    if e.downcast_ref::<ApiError>()
                        .is_some_and(|e| e.code == "agent_not_found") =>
                {
                    return Ok(None);
                }
                Ok(_) => return Ok(None),
                Err(e) => return Err(e),
            };
        };
        let pane = field(&agent, "pane_id")?.to_owned();
        let status = if agent["agent_status"] == "blocked" {
            "blocked"
        } else if reported.is_some() && argv.is_some() {
            "ready"
        } else {
            "pending"
        };
        let mut running = Value::Null;
        let result = match (&entry.conversation, &reported, &argv) {
            (Some(expected), Some(other), _) if expected != other => "conversation_mismatch",
            // Not the session's own options (model, effort): a resume that dropped them.
            (_, _, Some(Argv::Other(found))) => {
                running = json!(found);
                "argv_mismatch"
            }
            (_, Some(_), Some(Argv::Matches)) => {
                // Insurance only: the add or restore that started it reported already, and
                // the argv just matched. Herdr may refuse a report right after a start.
                if let Some(c) = reported.as_deref().or(entry.conversation.as_deref()) {
                    let _ = report_resume(&self.client, None, entry.kind, &entry.argv, c, &pane);
                }
                "already_live"
            }
            // Within NATIVE_WAIT it showed no conversation or no running process to check.
            _ => "unverified",
        };
        // Herdr resumes a conversation in every pane that recorded it: another harness on the same
        // conversation is a second writer, never already_live.
        let mut others = Vec::new();
        if let Some(c) = reported.as_deref().or(entry.conversation.as_deref()) {
            for other in self.agents()? {
                if other["pane_id"] != pane.as_str()
                    && (conversation(&other) == Some(c)
                        || (other["agent"] == entry.kind.name()
                            && super::claim::identify(&self.client, entry.kind.name(), &other, c)
                                .is_some_and(|(ours, _)| ours)))
                {
                    others.push(other["pane_id"].clone());
                }
            }
        }
        let result = if others.is_empty() {
            result
        } else {
            "duplicate"
        };
        let mut row = json!({"name":name,"result":result,"pane":pane,"tab":agent["tab_id"],
            "status":status,"agent_status":agent["agent_status"],"conversation":entry.conversation,
            "reported":reported});
        if result == "duplicate" {
            let mut panes = vec![json!(pane)];
            panes.extend(others.iter().cloned());
            row["panes"] = json!(panes);
            row["others"] = json!(others);
            row["reason"] = json!(format!(
                "Herdr resumed this conversation in more than one pane ({pane} and {}); quit the extra harnesses by hand, close the panes that are not yours, then run restore again",
                others
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if result == "unverified" {
            row["reason"] = json!(format!(
                "{name} is listed but within {}s did not show both its conversation and a running process with its stored options; held messages wait; run restore again or inspect pane {pane}",
                NATIVE_WAIT.as_secs()
            ));
        }
        if result == "argv_mismatch" {
            row["expected_argv"] = json!(entry.argv);
            row["running_argv"] = running;
            row["reason"] = json!(format!(
                "{name} runs without its stored options; quit it and run pctl session restore {name} (Herdr's native resume needs PCTL's resume report, or resume_agents_on_restore = false)"
            ));
        }
        Ok(Some(row))
    }
    /// A new tab labelled with the session name in the project's workspace, its pane running the
    /// admitted harness. A missing workspace is created with the launch: its first pane is the
    /// harness, so no shell tab exists that a person could use and PCTL would have to close.
    fn restore_tab(
        &self,
        entry: &Entry,
        server: &Server,
        admitted: &super::claim::Admitted,
        codex_pane: Option<usize>,
    ) -> Result<Value> {
        let tab = if let Some(workspace) = self.project_workspace(&entry.project)? {
            self.start_at(
                server,
                launch::Create::Tab {
                    workspace: field(&workspace, "workspace_id")?,
                    label: &entry.name,
                    cwd: &entry.cwd,
                    focus: false,
                },
                admitted,
                codex_pane,
            )?
        } else {
            let created = self.start_at(
                server,
                launch::Create::Workspace {
                    label: &entry.project,
                    cwd: &entry.cwd,
                    focus: false,
                },
                admitted,
                codex_pane,
            )?;
            self.rpc_at(
                server,
                "tab.rename",
                json!({"tab_id":field(&created["tab"],"tab_id")?,"label":entry.name}),
            )?;
            created
        };
        if entry.role == "main" {
            self.rpc_at(
                server,
                "tab.move",
                json!({"tab_id":field(&tab["tab"],"tab_id")?,"insert_index":0}),
            )?;
        }
        Ok(tab)
    }
    /// Quits an idle harness natively after its replacement has been admitted. Its pane stays;
    /// the caller waits for the processes and saved resume record to retire before creating.
    fn quit_to_shell(&self, name: &str, kind: Kind, live: &Value, server: &Server) -> Result<()> {
        let pane = field(live, "pane_id")?;
        ensure!(
            matches!(live["agent_status"].as_str(), Some("idle" | "done"))
                && live["launch_pending"] != true,
            "session is not idle; restart refused"
        );
        let raw = self.rpc_at(
            server,
            "agent.read",
            json!({"target":pane,"source":"visible","format":"ansi","strip_ansi":false}),
        )?;
        crate::tell::ensure_empty_composer(
            kind.name(),
            raw["read"]["text"]
                .as_str()
                .context("missing Herdr read text")?,
        )?;
        let current = self.rpc_at(server, "agent.get", json!({"target":pane}))?;
        ensure!(
            super::same_occupant(live, &current["agent"]),
            "occupant changed before native quit"
        );
        self.rpc_at(
            server,
            "agent.prompt",
            json!({"target":pane,"text":kind.quit()}),
        )?;
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.agents()?.iter().any(|a| a["name"] == name) {
            ensure!(
                Instant::now() < deadline,
                "native quit not settled; do not replay"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }
}

use super::claim::plain_id;

/// Restore refuses beside a harness of the session's kind it cannot identify.
fn unidentified(name: &str, kind: Kind, panes: &[String]) -> Value {
    json!({"name":name,"result":"refused","panes":panes,"reason":format!(
        "{} runs unnamed in {} {} of the project's workspace and within {}s showed no conversation (no report, no rollout file, no id on its command line); restore never starts a second writer beside a harness it cannot identify: quit it or wait for it to show its conversation, then run restore again",
        kind.name(),
        if panes.len() == 1 { "pane" } else { "panes" },
        panes.join(", "),
        IDENTIFY_WAIT.as_secs()
    )})
}

/// Herdr resumed the conversation in more than one pane: report every pane, start nothing.
fn duplicate(name: &str, conversation: &str, panes: &[&str]) -> Value {
    json!({"name":name,"result":"duplicate","conversation":conversation,"panes":panes,"reason":format!(
        "Herdr resumed this conversation in more than one pane ({}); quit the extra harnesses by hand, close the panes that are not yours, then run restore again",
        panes.join(", ")
    )})
}

/// The command a person runs to close a pane PCTL left in place, on this Herdr session.
pub(super) fn close_command(pane: &str) -> String {
    match std::env::var("HERDR_SESSION") {
        Ok(session) if !session.is_empty() && session != "default" => {
            format!("herdr --session {session} pane close {pane}")
        }
        _ => match std::env::var("HERDR_SOCKET_PATH") {
            Ok(socket) if !socket.is_empty() => format!(
                "HERDR_SOCKET_PATH={} herdr pane close {pane}",
                launch::sh_quote(&socket)
            ),
            _ => format!("herdr pane close {pane}"),
        },
    }
}

/// Herdr's (possibly stale) record of the conversation a pane's harness reported.
fn conversation_of(pane: &Value) -> Option<&str> {
    conversation(pane)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }
    #[test]
    fn a_command_line_names_the_conversation_it_resumes() {
        let resumed = |kind: Kind, argv: &[String]| super::super::claim::resumed(kind.name(), argv);
        let codex = words("codex -c a=b -m m resume 01a1cac4-0b19 -c x=y");
        assert_eq!(
            resumed(Kind::Codex, &codex).as_deref(),
            Some("01a1cac4-0b19")
        );
        assert_eq!(resumed(Kind::Codex, &words("codex resume --last")), None);
        assert_eq!(resumed(Kind::Codex, &words("codex -m m")), None);
        let claude = words("claude --model m --resume=abc-1");
        assert_eq!(resumed(Kind::Claude, &claude).as_deref(), Some("abc-1"));
        assert_eq!(
            resumed(Kind::Claude, &words("claude -r abc")).as_deref(),
            Some("abc")
        );
        assert_eq!(resumed(Kind::Claude, &words("claude --continue")), None);
        let opencode = words("opencode -s ses_1");
        assert_eq!(resumed(Kind::Opencode, &opencode).as_deref(), Some("ses_1"));
        assert!(!plain_id("-x") && !plain_id("") && !plain_id("a b") && plain_id("ses_1-a"));
    }
}
