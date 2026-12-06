//! Advanced raw tmux entry. Project and agent names are static tmux user options;
//! every attach targets a verified registered agent pane and never creates a UI or server.
use crate::Core;
pub(crate) use crate::backend::literal;
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::{fs, path::Path};

impl Core {
    /// A project ID from its ID or its unique name.
    pub fn resolve_project(&self, name_or_id: &str) -> Result<String> {
        let r = self.registry()?;
        if r.projects.iter().any(|p| p.id == name_or_id) {
            return Ok(name_or_id.into());
        }
        let found: Vec<_> = r.projects.iter().filter(|p| p.name == name_or_id).collect();
        match found[..] {
            [p] => Ok(p.id.clone()),
            [] => bail!("project not found: {name_or_id}"),
            _ => bail!(
                "ambiguous: {} projects are named {name_or_id}; use the ID",
                found.len()
            ),
        }
    }

    /// Seed a legacy viewer once, then apply an explicit relative move to fresh owner state.
    pub fn order_project(
        &self,
        project: Option<&str>,
        up: bool,
        legacy: &[String],
    ) -> Result<serde_json::Value> {
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        if let Some(id) = project {
            ensure!(
                r.projects.iter().any(|p| p.id == id),
                "project ID not found: {id}"
            );
        }
        let before = r.projects.clone();
        let ordered = r.project_ordered;
        if !r.project_ordered {
            let mut order = Vec::new();
            for name in legacy {
                let mut found = r.projects.iter().filter(|p| &p.name == name);
                if let Some(p) = found.next() {
                    ensure!(
                        found.next().is_none(),
                        "ambiguous legacy project name: {name}; project order unchanged"
                    );
                    if !order.contains(&p.id) {
                        order.push(p.id.clone());
                    }
                }
            }
            if !order.is_empty() {
                r.projects.sort_by_key(|p| {
                    order
                        .iter()
                        .position(|id| id == &p.id)
                        .unwrap_or(usize::MAX)
                });
                r.project_ordered = true;
            }
        }
        if let Some(id) = project {
            let i = r
                .projects
                .iter()
                .position(|p| p.id == id)
                .expect("checked under lock");
            let j = if up {
                i.saturating_sub(1)
            } else {
                (i + 1).min(r.projects.len() - 1)
            };
            r.projects.swap(i, j);
            r.project_ordered = true;
        }
        if ordered != r.project_ordered || before != r.projects {
            self.save(&r)?;
        }
        Ok(serde_json::json!({"project_ordered":r.project_ordered,"changed":before != r.projects}))
    }

    /// Remove only registry/view metadata; registrations of every session status hold the project.
    pub fn remove_project(&self, project: &str) -> Result<serde_json::Value> {
        let _lock = self.lock()?;
        let id = self.resolve_project(project)?;
        let mut r = self.registry()?;
        let p = r
            .projects
            .iter()
            .find(|p| p.id == id)
            .context("project not found")?
            .clone();
        let sessions: Vec<_> = r
            .agents
            .iter()
            .filter(|a| a.project_id == id)
            .map(|a| &a.name)
            .collect();
        let runs: Vec<_> = r
            .runs
            .iter()
            .filter(|run| run.project_id == id)
            .map(|run| &run.id)
            .collect();
        let docs = self.project_listed_documents(&p.name)?;
        ensure!(
            sessions.is_empty() && runs.is_empty() && docs.is_empty(),
            "project_not_empty: sessions={sessions:?}; runs={runs:?}; documents={}",
            serde_json::json!(docs.iter().map(|d| (&d.id, &d.title)).collect::<Vec<_>>())
        );
        ensure!(
            Path::new(&id)
                .file_name()
                .is_some_and(|n| n == std::ffi::OsStr::new(&id)),
            "invalid project ID for layout cleanup"
        );
        let layout_dir = self.state.join("layout");
        match fs::symlink_metadata(&layout_dir) {
            Ok(_) => crate::private_path(&layout_dir, true)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let view_path = self.state.join("app-view.json");
        let view = match fs::read(&view_path) {
            Ok(bytes) => Some(
                serde_json::from_slice::<serde_json::Value>(&bytes)
                    .context("cannot clean app-view.json")?,
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        if let Some(mut view) = view {
            ensure!(
                view.is_object(),
                "cannot clean app-view.json: expected an object"
            );
            let same_name = r
                .projects
                .iter()
                .any(|other| other.id != id && other.name == p.name);
            clean_project_view(&mut view, &id, (!same_name).then_some(p.name.as_str()));
            crate::atomic_json(&view_path, &view)?;
        }
        let layout = self.state.join("layout").join(format!("{id}.json"));
        let layout_trash = match fs::symlink_metadata(&layout) {
            Ok(meta) => {
                ensure!(
                    meta.is_file() || meta.file_type().is_symlink(),
                    "project layout is not a file"
                );
                let trash = std::path::PathBuf::from(std::env::var_os("HOME").context("HOME")?)
                    .join(".Trash");
                fs::create_dir_all(&trash)?;
                let to = trash.join(format!("pctl-layout-{}.json", crate::id()));
                fs::rename(&layout, &to).context("moving project layout to Trash")?;
                Some(to)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        r.projects.retain(|p| p.id != id);
        self.save(&r)?;
        Ok(serde_json::json!({"removed":id,"name":p.name,"layout_trash":layout_trash}))
    }

    /// Raw tmux entry: only a registered, verified agent pane, never a legacy control window.
    pub fn attach(&self, project: &str) -> Result<()> {
        self.attach_agent(Some(project))
    }
    pub fn open_default(&self) -> Result<()> {
        self.attach_agent(None)
    }
    fn attach_agent(&self, project: Option<&str>) -> Result<()> {
        let outer = std::env::var("TMUX").ok();
        if let Some(outer) = &outer {
            let socket = outer.split(',').next().unwrap_or_default();
            ensure!(
                fs::canonicalize(socket)
                    .ok()
                    .zip(fs::canonicalize(self.state.join("tmux.sock")).ok())
                    .is_some_and(|(a, b)| a == b),
                "already inside another tmux; detach from it first (tmux would nest)"
            );
        }
        let pane = {
            let _lock = self.lock()?;
            let r = self.registry()?;
            ensure!(
                self.server().map_err(|_| anyhow!(
                    "no PCTL server is running; open pctl and start an agent"
                ))? == r.server_instance,
                "this tmux server does not belong to this PCTL state; controls locked"
            );
            self.retire_old_panel()?;
            let panes = self.panes()?;
            let eligible: Vec<_> = r
                .runs
                .iter()
                .filter_map(|run| {
                    let a = r.agents.iter().find(|a| a.id == run.agent_id)?;
                    let p = panes.iter().find(|p| {
                        p.pane == run.pane
                            && p.run == run.id
                            && p.agent == a.id
                            && p.project == a.project_id
                    })?;
                    self.guard(&r, &a.id, &run.id, false)
                        .ok()
                        .map(|_| (a.project_id.as_str(), p))
                })
                .collect();
            let rows = self.backend().project_activity()?;
            let target = match project {
                Some(id) => id.to_string(),
                None => rows
                    .iter()
                    .filter(|row| eligible.iter().any(|(id, _)| *id == row.project))
                    .map(|row| ((row.last_attached, row.activity), row.project.clone()))
                    .max()
                    .map(|(_, id)| id)
                    .context("no agent window to attach; open pctl and start an agent")?,
            };
            let candidates: Vec<_> = eligible
                .into_iter()
                .filter(|(id, _)| *id == target)
                .map(|(_, p)| p)
                .collect();
            let first = candidates
                .first()
                .context("no agent window to attach; open pctl and start an agent")?;
            let (window, pane) = self.backend().active_selection(&first.session)?;
            let picked = candidates
                .iter()
                .find(|p| p.window == window && p.pane == pane)
                .or_else(|| candidates.iter().find(|p| p.window == window))
                .unwrap_or(first);
            (**picked).clone()
        };
        self.backend().attach_person(&pane, outer.as_deref())
    }

    /// Retire only exact old PCTL routes on this verified server; leave every existing pane alone.
    pub(crate) fn retire_old_panel(&self) -> Result<()> {
        let Ok(marker) = self.server() else {
            return Ok(());
        };
        ensure!(
            marker == self.registry()?.server_instance,
            "server identity changed; controls locked"
        );
        self.backend().retire_legacy_routes()
    }

    pub(crate) fn legacy_sidebar(&self, r: &crate::Registry, pane: &crate::Pane) -> bool {
        let Some(v) = fs::read(self.state.join("sidebar.json"))
            .ok()
            .and_then(|s| serde_json::from_slice::<serde_json::Value>(&s).ok())
        else {
            return false;
        };
        let Some(id) = v["id"].as_str().filter(|id| !id.is_empty()) else {
            return false;
        };
        if v["server_instance"] != r.server_instance
            || v["pane"] != pane.pane
            || !pane.agent.is_empty()
            || (!pane.dead
                && (v["pid"] != pane.pid
                    || crate::process_start(&pane.pid).ok().as_deref()
                        != v["process_start"].as_str()))
        {
            return false;
        }
        self.backend()
            .legacy_sidebar_matches(&pane.pane, id, &r.server_instance)
    }
}

fn clean_project_view(view: &mut serde_json::Value, id: &str, name: Option<&str>) {
    let matches = |v: &serde_json::Value| v.as_str().is_some_and(|s| s == id || name == Some(s));
    let local = |v: &serde_json::Value| v["machine"].as_str().unwrap_or_default().is_empty();
    if local(view) && matches(&view["project"]) {
        view["project"] = serde_json::Value::Null;
        view["machine"] = serde_json::Value::Null;
    }
    for key in ["projects", "layouts"] {
        if let Some(items) = view.get_mut(key).and_then(serde_json::Value::as_array_mut) {
            items.retain(|v| !(local(v) && matches(&v["project"])));
        }
    }
    if let Some(tabs) = view
        .get_mut("tabs")
        .and_then(serde_json::Value::as_object_mut)
    {
        tabs.remove(id);
        if let Some(name) = name {
            tabs.remove(name);
        }
    }
    if let Some(items) = view
        .get_mut("remote_tabs")
        .and_then(serde_json::Value::as_array_mut)
    {
        items.retain(|v| !(v[0].as_str().unwrap_or_default().is_empty() && matches(&v[1])));
    }
}
