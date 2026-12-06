use super::{Event, Roster, Sessions, conversation, field, now};
use anyhow::{Context, Result};
use fs2::FileExt;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, OpenOptions},
    os::unix::fs::OpenOptionsExt,
};

impl Sessions {
    fn hint(&self) -> std::path::PathBuf {
        self.log.path().with_extension("reconcile-pending")
    }
    fn coordination(&self, hook: bool) -> Result<Option<File>> {
        std::fs::create_dir_all(self.log.path().parent().context("roster parent")?)?;
        if hook {
            // Publish before trying, so an active reconciler observes the dropped hook.
            OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(self.hint())?;
            if self.log.try_lock()?.is_none() {
                return Ok(None);
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(self.log.path().with_extension("reconcile-lock"))?;
        if hook {
            match file.try_lock_exclusive() {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) => return Err(e.into()),
            }
        } else {
            file.lock_exclusive()?;
        }
        Ok(Some(file))
    }
    pub fn hook(&self, startup: bool) -> Result<Value> {
        if std::env::var_os("PCTL_RUN").is_some() {
            return Ok(json!({"ok":true,"worker":true}));
        }
        let Some(guard) = self.coordination(true)? else {
            return Ok(json!({"ok":true,"deferred":true}));
        };
        if startup {
            self.clear_token_cache()?;
        }
        let (_, agents) = self.reconcile_locked()?;
        if startup {
            self.view()?;
        }
        drop(guard);
        if self.hint().try_exists()? {
            self.hook(false)?;
        }
        let mut out = json!({"ok":true,"agents":agents.len()});
        if startup {
            // Starts on Herdr need PCTL's launch shell as Herdr's default_shell.
            out["launch_shell"] = super::launch::check(&self.client)
                .unwrap_or_else(|e| json!({"ok":false,"problem":format!("{e:#}")}));
        }
        Ok(out)
    }
    fn clear_token_cache(&self) -> Result<()> {
        match std::fs::remove_file(self.log.path().with_extension("tokens.json")) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
    pub(super) fn view(&self) -> Result<Value> {
        self.client.rpc("agent.view.set", json!({"source":"pctl:roster", "label":"Projects", "sort":[{"field":{"token":"project"}},{"field":{"token":"role"}},{"field":"workspace_order"},{"field":"tab_order"}]}))
    }
    /// The coordination lock serializes RPCs; ledger locks cover only local read/append operations.
    pub fn reconcile(&self) -> Result<(Roster, Vec<Value>)> {
        loop {
            let guard = self.coordination(false)?;
            let result = self.reconcile_locked()?;
            drop(guard);
            if !self.hint().try_exists()? {
                return Ok(result);
            }
        }
    }
    fn reconcile_locked(&self) -> Result<(Roster, Vec<Value>)> {
        loop {
            match std::fs::remove_file(self.hint()) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            let result = self.reconcile_once()?;
            if !self.hint().try_exists()? {
                return Ok(result);
            }
        }
    }
    fn reconcile_once(&self) -> Result<(Roster, Vec<Value>)> {
        let mut roster = self.log.read()?;
        let mut agents = self.agents()?;
        let mut conversations: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for entry in roster.entries.values().filter(|e| e.closed.is_none()) {
            if let Some(c) = &entry.conversation {
                conversations
                    .entry((entry.kind.name(), c.clone()))
                    .or_default()
                    .push(entry.name.clone());
            }
        }
        for names in conversations.values().filter(|v| v.len() > 1) {
            for name in names {
                roster.problems.insert(
                    name.clone(),
                    "multiple roster sessions share a conversation; cannot reconcile ownership"
                        .into(),
                );
            }
        }
        let cache_path = self.log.path().with_extension("tokens.json");
        let mut cache: BTreeMap<String, Value> = match std::fs::read(&cache_path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e.into()),
        };
        let old_cache = cache.clone();
        let mut resting = BTreeSet::new();
        let mut present = BTreeSet::new();
        for entry in roster.entries.values_mut().filter(|e| e.closed.is_none()) {
            if roster.problems.contains_key(&entry.name) {
                continue;
            }
            let named: Vec<_> = agents
                .iter()
                .enumerate()
                .filter(|(_, a)| a["name"] == entry.name)
                .map(|(i, _)| i)
                .collect();
            let matches: Vec<_> = if named.is_empty() {
                agents
                    .iter()
                    .enumerate()
                    .filter(|(_, a)| {
                        a["name"].as_str().is_none_or(str::is_empty)
                            && a["agent"] == entry.kind.name()
                            && entry
                                .conversation
                                .as_deref()
                                .is_some_and(|c| conversation(a) == Some(c))
                    })
                    .map(|(i, _)| i)
                    .collect()
            } else {
                named.clone()
            };
            if matches.len() > 1 {
                roster.problems.insert(
                    entry.name.clone(),
                    "ambiguous Herdr name or conversation".into(),
                );
                continue;
            }
            let Some(index) = matches.first().copied() else {
                continue;
            };
            if !agents[index]["agent"].is_null() && agents[index]["agent"] != entry.kind.name() {
                roster.problems.insert(
                    entry.name.clone(),
                    "Herdr name has a different harness; refusing ownership".into(),
                );
                continue;
            }
            if named.is_empty() {
                self.client.rpc(
                    "agent.rename",
                    json!({"target":field(&agents[index], "pane_id")?, "name":entry.name}),
                )?;
                agents[index]["name"] = json!(entry.name);
            }
            let agent = &agents[index];
            if !entry.appeared && agent["agent"] == entry.kind.name() && entry.created.is_some() {
                self.log.lock()?.append(&Event::Appeared {
                    t: now(),
                    name: entry.name.clone(),
                })?;
                entry.appeared = true;
            }
            if let Some(c) =
                conversation(agent).filter(|c| entry.conversation.as_deref() != Some(c))
            {
                let mut log = self.log.lock()?;
                let latest = log.read()?;
                if let Some(latest) = latest
                    .entries
                    .get(&entry.name)
                    .filter(|e| e.closed.is_none())
                    && latest.conversation.as_deref() != Some(c)
                {
                    log.append(&Event::Session {
                        t: now(),
                        name: entry.name.clone(),
                        conversation: c.into(),
                    })?;
                    // Herdr's next native resume runs the stored options, not a bare resume.
                    // Best effort here: restore checks the argv of whatever resumes.
                    let _ = super::report_resume(
                        &self.client,
                        None,
                        entry.kind,
                        &entry.argv,
                        c,
                        field(agent, "pane_id")?,
                    );
                }
                entry.conversation = Some(c.into());
            }
            if self.is_shell(agent)? {
                resting.insert(agent["pane_id"].to_string());
                continue;
            }
            let pane = field(agent, "pane_id")?;
            let key = format!("{pane}:{}", agent["terminal_id"]);
            let is_main = roster
                .mains
                .get(&entry.project)
                .map(|n| n == &entry.name)
                .unwrap_or(entry.role == "main");
            let mut counts = [0u32; 3];
            if is_main {
                for task in roster
                    .tasks
                    .values()
                    .filter(|t| t.task.project == entry.project)
                {
                    let state = super::ledger::state(
                        task.turn(),
                        task.result(),
                        task.verdict(),
                        super::storage::busy(task)?,
                    );
                    if let Some(i) = [
                        super::ledger::State::Running,
                        super::ledger::State::NeedsInput,
                        super::ledger::State::Reported,
                    ]
                    .iter()
                    .position(|s| *s == state)
                    {
                        counts[i] += 1;
                    }
                }
            }
            let asks = if is_main {
                roster
                    .inbox
                    .values()
                    .filter(|item| item.open() && item.ask.project == entry.project)
                    .count()
            } else {
                0
            };
            let tokens = json!({"project":entry.project,"role":entry.role,"main":is_main.to_string(),"asks":asks.to_string(),"running":counts[0].to_string(),"needs_input":counts[1].to_string(),"reported":counts[2].to_string()});
            present.insert(key.clone());
            let cached = json!({"tokens":tokens,"label":entry.name});
            if cache.get(&key) != Some(&cached) {
                self.client.rpc("pane.report_metadata", json!({"pane_id":pane,"source":"pctl:roster","agent":entry.kind.name(),"tokens":tokens}))?;
                self.mark_pane(pane, &entry.name)?;
                cache.insert(key, cached);
            }
        }
        cache.retain(|key, _| present.contains(key));
        if cache != old_cache {
            let temp = cache_path.with_extension("tmp");
            std::fs::write(&temp, serde_json::to_vec(&cache)?)?;
            std::fs::rename(temp, cache_path)?;
        }
        agents.retain(|a| !resting.contains(&a["pane_id"].to_string()));
        super::tasks::reconcile_tasks(&mut roster)?;
        self.notify_handover(&roster, &agents)?;
        super::tasks::notify(&roster, Some((self, &agents)))?;

        Ok((roster, agents))
    }
}

impl Sessions {
    fn notify_handover(&self, roster: &Roster, agents: &[Value]) -> Result<()> {
        for (project, handover) in roster.handovers.iter().filter(|(_, h)| !h.told) {
            let Some(main) = roster.mains.get(project) else {
                continue;
            };
            if !agents.iter().any(|a| {
                a["name"] == *main && matches!(a["agent_status"].as_str(), Some("idle" | "done"))
            }) {
                continue;
            }
            let tasks: Vec<_> = roster
                .tasks
                .values()
                .filter(|t| t.task.project == *project && t.verdict().is_none())
                .map(|t| t.task.id.as_str())
                .collect();
            let inbox: Vec<_> = roster
                .inbox
                .values()
                .filter(|i| i.open() && i.ask.project == *project)
                .map(|i| i.ask.id.as_str())
                .collect();
            let folder = self
                .log
                .path()
                .parent()
                .context("ledger parent")?
                .join("notices");
            super::storage::private_dir(&folder)?;
            let path = folder.join(format!("main-{}.json", &handover.id[..8]));
            super::storage::replace(
                &path,
                &serde_json::to_vec_pretty(
                    &json!({"project":project,"handover":handover,"open_tasks":tasks,"open_inbox":inbox}),
                )?,
            )?;
            let short = |ids: &Vec<&str>| {
                ids.iter()
                    .map(|id| id.chars().take(8).collect::<String>())
                    .collect::<Vec<_>>()
                    .join(",")
            };
            let summary = format!(
                "open tasks {}; open inbox {}; tasks [{}]; inbox [{}]",
                tasks.len(),
                inbox.len(),
                short(&tasks),
                short(&inbox)
            );
            let text = super::notice::build(
                &[super::notice::Item {
                    task: "main",
                    worker: main,
                    transition: "handover",
                    summary: &summary,
                }],
                &path,
            )?;
            self.guarded_notice(roster, agents, main, &text, || {
                let mut log = self.log.lock()?;
                let latest = log.read()?;
                if !latest
                    .handovers
                    .get(project)
                    .is_some_and(|h| h.id == handover.id && !h.told)
                {
                    return Ok(false);
                }
                log.append(&Event::MainTold {
                    t: now(),
                    project: project.clone(),
                    handover: handover.id.clone(),
                })?;
                Ok(true)
            })?;
        }
        Ok(())
    }
    pub(super) fn guarded_notice(
        &self,
        roster: &Roster,
        agents: &[Value],
        main: &str,
        text: &str,
        reserve: impl FnOnce() -> Result<bool>,
    ) -> Result<bool> {
        self.guarded_notice_with(roster, agents, main, || {
            Ok(Some((text.to_owned(), reserve)))
        })
    }
    pub(super) fn guarded_notice_with<F: FnOnce() -> Result<bool>>(
        &self,
        roster: &Roster,
        agents: &[Value],
        main: &str,
        prepare: impl FnOnce() -> Result<Option<(String, F)>>,
    ) -> Result<bool> {
        if roster.problems.contains_key(main) {
            return Ok(false);
        }
        let matches: Vec<_> = agents.iter().filter(|a| a["name"] == main).collect();
        let Some(agent) = matches.first().filter(|_| matches.len() == 1) else {
            return Ok(false);
        };
        if !matches!(agent["agent_status"].as_str(), Some("idle" | "done"))
            || agent["interactive_ready"] == false
            || agent["launch_pending"] == true
        {
            return Ok(false);
        }
        let pane = super::field(agent, "pane_id")?;
        let process = self
            .client
            .rpc("pane.process_info", json!({"pane_id":pane}))?;
        let process = &process["process_info"];
        if process["foreground_process_group_id"].as_u64().is_none()
            || process["shell_pid"].as_u64().is_none()
            || process["shell_pid"] == process["foreground_process_group_id"]
            || !process["foreground_processes"]
                .as_array()
                .is_some_and(|p| !p.is_empty())
        {
            return Ok(false);
        }
        let raw = self.client.rpc(
            "agent.read",
            json!({"target":pane,"source":"visible","format":"ansi","strip_ansi":false}),
        )?;
        if super::super_guard(
            super::field(agent, "agent")?,
            raw["read"]["text"]
                .as_str()
                .context("missing Herdr screen")?,
        )
        .is_err()
        {
            return Ok(false);
        }
        let final_agent = self.client.rpc("agent.get", json!({"target":pane}))?;
        let final_process = self
            .client
            .rpc("pane.process_info", json!({"pane_id":pane}))?;
        if !super::same_occupant(agent, &final_agent["agent"])
            || ["state_change_seq", "completion_seq"]
                .iter()
                .any(|key| agent[*key] != final_agent["agent"][*key])
            || final_process["process_info"]["foreground_process_group_id"]
                != process["foreground_process_group_id"]
            || final_process["process_info"]["foreground_processes"]
                != process["foreground_processes"]
        {
            return Ok(false);
        }
        let current = self.client.rpc("agent.get", json!({"target":pane}))?;
        if !super::same_occupant(agent, &current["agent"]) {
            return Ok(false);
        }
        let raw = self.client.rpc(
            "agent.read",
            json!({"target":pane,"source":"visible","format":"ansi","strip_ansi":false}),
        )?;
        if super::super_guard(
            super::field(agent, "agent")?,
            raw["read"]["text"]
                .as_str()
                .context("missing Herdr screen")?,
        )
        .is_err()
        {
            return Ok(false);
        }
        let Some((text, reserve)) = prepare()? else {
            return Ok(false);
        };
        use sha2::{Digest, Sha256};
        let folder = self
            .log
            .path()
            .parent()
            .context("ledger parent")?
            .join("notices");
        super::storage::private_dir(&folder)?;
        let path = folder.join(format!(
            "{:x}.json",
            Sha256::digest(format!("{main}:{text}").as_bytes())
        ));
        super::notice::deliver(
            &path,
            || match self
                .client
                .rpc("agent.prompt", json!({"target":pane,"text":text}))
            {
                Ok(receipt)
                    if matches!(receipt["result"].as_str(), Some("refused" | "blocked")) =>
                {
                    Ok(receipt)
                }
                Ok(receipt) => Ok(json!({"result":"accepted", "to":main, "receipt":receipt})),
                Err(e) if e.downcast_ref::<super::client::ApiError>().is_some() => {
                    Ok(json!({"result":"refused","to":main,"error":format!("{e:#}")}))
                }
                Err(e) => {
                    Ok(json!({"result":"outcome_unknown","to":main,"error":format!("{e:#}")}))
                }
            },
            reserve,
        )
    }
}
