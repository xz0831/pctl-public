//! A main is a registered session, independent of its mutable display name and run.
use crate::app::keys::{config_path, section, section_names};
use crate::{Agent, Core, Registry, docs};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

/// `[projects.<name>] main = "<session>"` and `[admin] sessions = ["<session>", …]` from config.toml.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Mains {
    /// (project name, session name)
    pub mains: Vec<(String, String)>,
    /// Sessions that may assign a project's main when it has none that runs.
    pub admins: Vec<String>,
}

impl Mains {
    pub fn from_text(text: &str) -> Mains {
        let mains = section_names(text, "projects.")
            .into_iter()
            .filter_map(|name| {
                let keys = section(text, &format!("projects.{name}"));
                let (_, v) = keys.iter().rev().find(|(k, _)| k == "main")?;
                Some((name, v.trim_matches('\'').to_string())).filter(|(_, v)| !v.is_empty())
            })
            .collect();
        let admins = section(text, "admin")
            .iter()
            .rev()
            .find(|(k, _)| k == "sessions")
            .map(|(_, v)| {
                v.trim_matches(['[', ']'])
                    .split(',')
                    .map(|n| n.trim().trim_matches(['"', '\'']).to_string())
                    .filter(|n| !n.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        Mains { mains, admins }
    }
    pub fn load() -> Mains {
        config_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|t| Mains::from_text(&t))
            .unwrap_or_default()
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Change<'a> {
    Person,
    Vacant,
    Handover(&'a str),
}

impl Registry {
    pub fn project_gone(&self, p: &crate::Project) -> bool {
        !self.agents.iter().any(|a| a.project_id == p.id)
            && matches!(std::path::Path::new(&p.root).try_exists(), Ok(false))
    }
    pub fn project_main(&self, project: &str) -> Result<Option<&Agent>> {
        let p = self
            .projects
            .iter()
            .find(|p| p.id == project)
            .context("project not found")?;
        let candidates = self
            .agents
            .iter()
            .filter(|a| a.project_id == p.id && !docs::is_viewer(&a.argv));
        if let Some(id) = &p.main_agent_id {
            return Ok(candidates.into_iter().find(|a| &a.id == id));
        }
        let mut legacy = candidates.filter(|a| a.name.ends_with("-main"));
        let first = legacy.next();
        ensure!(legacy.next().is_none(), "project_main_ambiguous");
        Ok(first)
    }
}
impl Core {
    /// Apply `[projects.<name>] main`: the configured session becomes the main of a project that
    /// has none (no assignment, or one whose session is gone). An assigned main that is registered
    /// is never replaced here, running or not. Returns `(project, session)` for each change.
    pub fn settle_mains(&self) -> Vec<(String, String)> {
        let cfg = Mains::load();
        if cfg.mains.is_empty() {
            return vec![];
        }
        let Ok(_lock) = self.lock() else {
            return vec![];
        };
        let Ok(mut r) = self.registry() else {
            return vec![];
        };
        let mut changed = vec![];
        for (project, session) in &cfg.mains {
            let Some(p) = r.projects.iter().find(|p| &p.name == project) else {
                continue;
            };
            let has = |id: &String| r.agents.iter().any(|a| &a.id == id && a.project_id == p.id);
            if p.main_agent_id.as_ref().is_some_and(has) {
                continue;
            }
            let mut named = r.agents.iter().filter(|a| {
                a.project_id == p.id && &a.name == session && !docs::is_viewer(&a.argv)
            });
            let (Some(a), None) = (named.next(), named.next()) else {
                continue;
            };
            let (pid, aid) = (p.id.clone(), a.id.clone());
            if let Some(p) = r.projects.iter_mut().find(|p| p.id == pid) {
                p.main_agent_id = Some(aid);
                changed.push((project.clone(), session.clone()));
            }
        }
        if !changed.is_empty() {
            let _ = self.save(&r);
            for (project, session) in &changed {
                let _ = self.audit("main_configured", project, session);
            }
        }
        changed
    }
    pub fn project_main_view(&self, project: &str) -> Result<Value> {
        let r = self.registry()?;
        let matches: Vec<_> = r
            .projects
            .iter()
            .filter(|p| p.id == project || p.name == project)
            .collect();
        ensure!(
            matches.len() == 1,
            "project missing or ambiguous; use its ID"
        );
        let p = matches[0];
        let a = r.project_main(&p.id)?;
        Ok(json!({"project_id":p.id,"main_agent_id":p.main_agent_id,
            "agent_id":a.map(|a| &a.id),"name":a.map(|a| &a.name)}))
    }
    /// Never re-resolve a UI snapshot by name: both arguments are registration IDs.
    pub(crate) fn set_project_main(
        &self,
        project: &str,
        agent: &str,
        change: Change<'_>,
    ) -> Result<Value> {
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        if let Change::Handover(expected) = change {
            ensure!(
                r.project_main(project)
                    .ok()
                    .flatten()
                    .is_some_and(|main| main.id == expected),
                "main_changed: project main changed since the handover was requested"
            );
        }
        // Hold the same operation lock as restart through the role write, including its no-run gap.
        let _main_op = if matches!(change, Change::Vacant)
            && let Some(main) = r.project_main(project)?
            && main.id != agent
        {
            let op = match self.op_try(&main.id) {
                Ok(op) => op,
                Err(error) if error.to_string().starts_with("busy:") => {
                    anyhow::bail!(
                        "main_live: {} is changing; its operation must finish before another session takes main",
                        main.name
                    );
                }
                Err(error) => return Err(error),
            };
            if let Some(run) = r.runs.iter().find(|run| run.agent_id == main.id) {
                let pane = self.guard(&r, &main.id, &run.id, false)?;
                ensure!(
                    pane.dead,
                    "main_live: {} is running as main; only that main may hand over, or a person may replace it",
                    main.name
                );
            }
            Some(op)
        } else {
            None
        };
        let a = r
            .agents
            .iter()
            .find(|a| a.id == agent)
            .context("session registration missing; reopen the menu")?;
        ensure!(
            a.project_id == project,
            "session belongs to another project"
        );
        ensure!(
            !docs::is_viewer(&a.argv),
            "a document viewer cannot be project main"
        );
        let name = a.name.clone();
        if matches!(change, Change::Handover(id) if id == agent) {
            return Ok(
                json!({"project_id":project,"main_agent_id":agent,"name":name,"changed":false}),
            );
        }
        let p = r
            .projects
            .iter_mut()
            .find(|p| p.id == project)
            .context("project not found")?;
        let changed = p.main_agent_id.as_deref() != Some(agent);
        p.main_agent_id = Some(agent.into());
        if changed {
            self.save(&r)?;
        }
        Ok(json!({"project_id":project,"main_agent_id":agent,"name":name,"changed":changed}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vacant_main_cannot_be_taken_during_its_restart_operation() {
        let dir = tempfile::tempdir().unwrap();
        let c = Core::new(dir.path().join("s"), "/unused/tmux".into()).unwrap();
        let p = c.register_project("demo", dir.path()).unwrap();
        let lead = c
            .register_agent(&p.id, "lead", dir.path(), vec!["bash".into()], "generic")
            .unwrap();
        let next = c
            .register_agent(&p.id, "next", dir.path(), vec!["bash".into()], "generic")
            .unwrap();
        c.set_project_main(&p.id, &lead.id, Change::Person).unwrap();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let restarting = c.clone();
        let lead_id = lead.id.clone();
        let worker = std::thread::spawn(move || {
            let _op = restarting.op_lock(&lead_id).unwrap();
            locked_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(std::time::Duration::from_secs(5));
        });
        locked_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let result = c.set_project_main(&p.id, &next.id, Change::Vacant);
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        assert!(result.unwrap_err().to_string().starts_with("main_live:"));
        // The operation lock is a flock on an open file description; a process another test
        // forks at that moment holds a copy until its exec, so release is prompt, not instant.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match c.set_project_main(&p.id, &next.id, Change::Vacant) {
                Ok(_) => break,
                Err(e)
                    if e.to_string().starts_with("main_live:")
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(e) => panic!("vacant main not taken after the operation ended: {e}"),
            }
        }
    }

    #[test]
    fn project_main_rejects_stale_handover() {
        let dir = tempfile::tempdir().unwrap();
        let c = Core::new(dir.path().join("s"), "/unused/tmux".into()).unwrap();
        let p = c.register_project("demo", dir.path()).unwrap();
        let lead = c
            .register_agent(&p.id, "lead", dir.path(), vec!["bash".into()], "generic")
            .unwrap();
        let next = c
            .register_agent(&p.id, "next", dir.path(), vec!["bash".into()], "generic")
            .unwrap();
        let other = c
            .register_agent(&p.id, "other", dir.path(), vec!["bash".into()], "generic")
            .unwrap();
        c.set_project_main(&p.id, &lead.id, Change::Person).unwrap();
        let observed = c
            .registry()
            .unwrap()
            .project_main(&p.id)
            .unwrap()
            .unwrap()
            .id
            .clone();
        c.set_project_main(&p.id, &next.id, Change::Person).unwrap();
        let result = c.set_project_main(&p.id, &other.id, Change::Handover(&observed));
        assert!(result.unwrap_err().to_string().starts_with("main_changed:"));
        let self_result = c.set_project_main(&p.id, &lead.id, Change::Handover(&observed));
        assert!(
            self_result
                .unwrap_err()
                .to_string()
                .starts_with("main_changed:")
        );
        assert_eq!(
            c.registry()
                .unwrap()
                .project_main(&p.id)
                .unwrap()
                .unwrap()
                .id,
            next.id
        );
    }
    #[test]
    fn config_names_mains_and_admins() {
        let m = Mains::from_text(
            "[projects.env]\nmain = \"operator\"\n[projects.a.b]\nmain = 'x' # c\n[admin]\nsessions = [\"operator\", 'ops' ]\n[projects.none]\nother = 1\n",
        );
        assert_eq!(
            m.mains,
            [
                ("env".into(), "operator".into()),
                ("a.b".into(), "x".into())
            ]
        );
        assert_eq!(m.admins, ["operator", "ops"]);
        assert_eq!(Mains::from_text(""), Mains::default());
    }
    #[test]
    fn assignment_is_only_one_reference_and_unavailable_never_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let c = Core::new(dir.path().join("s"), "/unused/tmux".into()).unwrap();
        let p = c.register_project("p", dir.path()).unwrap();
        let other = c.register_project("q", dir.path()).unwrap();
        let a = c
            .register_agent(
                &p.id,
                "old-main",
                dir.path(),
                vec!["bash".into()],
                "generic",
            )
            .unwrap();
        let b = c
            .register_agent(&p.id, "chosen", dir.path(), vec!["bash".into()], "generic")
            .unwrap();
        let foreign = c
            .register_agent(
                &other.id,
                "foreign",
                dir.path(),
                vec!["bash".into()],
                "generic",
            )
            .unwrap();
        let before = c.registry().unwrap();
        assert_eq!(before.project_main(&p.id).unwrap().unwrap().id, a.id);
        assert!(
            c.set_project_main(&p.id, &foreign.id, Change::Person)
                .is_err()
        );
        assert_eq!(
            c.set_project_main(&p.id, &b.id, Change::Person).unwrap()["changed"],
            true
        );
        assert_eq!(
            c.set_project_main(&p.id, &b.id, Change::Person).unwrap()["changed"],
            false
        );
        let mut after = c.registry().unwrap();
        assert_eq!(after.agents, before.agents);
        assert_eq!(after.runs, before.runs);
        assert_eq!(after.project_main(&p.id).unwrap().unwrap().id, b.id);
        after.agents.retain(|a| a.id != b.id);
        c.save(&after).unwrap();
        assert!(c.registry().unwrap().project_main(&p.id).unwrap().is_none());
        assert_eq!(
            c.registry().unwrap().projects[0].main_agent_id,
            Some(b.id.clone())
        );
        let replacement = c
            .register_agent(&p.id, "chosen", dir.path(), vec!["bash".into()], "generic")
            .unwrap();
        assert_ne!(replacement.id, b.id);
        assert!(
            c.set_project_main(&p.id, &b.id, Change::Person).is_err(),
            "a stale menu must not assign a reused name"
        );
        assert!(c.registry().unwrap().project_main(&p.id).unwrap().is_none());
    }
    #[test]
    fn legacy_ambiguity_and_viewers_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let c = Core::new(dir.path().join("s"), "/unused/tmux".into()).unwrap();
        let p = c.register_project("p", dir.path()).unwrap();
        for name in ["a-main", "b-main"] {
            c.register_agent(&p.id, name, dir.path(), vec!["bash".into()], "generic")
                .unwrap();
        }
        assert!(c.registry().unwrap().project_main(&p.id).is_err());
        // Same native reader signature used by session observations.
        let viewer = c
            .register_agent(
                &p.id,
                "reader",
                dir.path(),
                vec!["pctl".into(), "view".into(), "doc.md".into()],
                "generic",
            )
            .unwrap();
        assert!(docs::is_viewer(&viewer.argv));
        assert!(
            c.set_project_main(&p.id, &viewer.id, Change::Person)
                .is_err()
        );
    }
}
