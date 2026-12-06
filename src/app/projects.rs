//! Per-device project presentation. Hiding never mutates sessions or shared cell layouts.
use super::*;

#[derive(Default)]
pub(super) struct Preferences {
    hidden: HashSet<Id>,
    order: Vec<Id>,
    changed: HashSet<Id>,
    reordered: bool,
    pub(super) seed_due: HashSet<String>,
}
fn ids(v: &Value) -> Vec<Id> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| Some(Id::new(p.get(0)?.as_str()?, p.get(1)?.as_str()?)))
        .collect()
}
fn values(ids: impl IntoIterator<Item = Id>) -> Value {
    let mut ids: Vec<_> = ids.into_iter().collect();
    ids.dedup();
    json!(
        ids.into_iter()
            .map(|p| [p.machine, p.name])
            .collect::<Vec<_>>()
    )
}
impl Preferences {
    pub(super) fn hidden(&self, p: &Id) -> bool {
        self.hidden.contains(p)
    }
    pub(super) fn load(&mut self, v: &Value) {
        self.hidden = ids(&v["hidden"]).into_iter().collect();
        self.order = ids(&v["order"]);
    }
    pub(super) fn json(&self) -> Value {
        let mut hidden: Vec<_> = self.hidden.iter().cloned().collect();
        hidden.sort_by(|a, b| (&a.machine, &a.name).cmp(&(&b.machine, &b.name)));
        json!({"hidden":values(hidden), "order":values(self.order.clone())})
    }
    pub(super) fn merged(&self, disk: &Value) -> Value {
        let mut p = Self::default();
        p.load(disk);
        for id in &self.changed {
            if self.hidden(id) {
                p.hidden.insert(id.clone());
            } else {
                p.hidden.remove(id);
            }
        }
        if self.reordered {
            p.order = self.order.clone();
        }
        p.json()
    }
    /// A project renamed: its place and visibility go with it, written with this app's next save.
    pub(super) fn rename(&mut self, old: &Id, new: &Id) {
        if self.hidden.remove(old) {
            self.hidden.insert(new.clone());
        }
        if let Some(at) = self.order.iter_mut().find(|p| *p == old) {
            *at = new.clone();
            self.reordered = true;
        }
        self.changed.insert(old.clone());
        self.changed.insert(new.clone());
    }
    /// Edits of this app not written yet.
    pub(super) fn pending(&self) -> bool {
        !self.changed.is_empty() || self.reordered
    }
    pub(super) fn saved(&mut self) {
        self.changed.clear();
        self.reordered = false;
    }
}
impl App {
    pub(super) fn ordered_projects<'a>(&self, m: &'a Mach) -> Vec<&'a (String, String)> {
        let mut projects: Vec<_> = m.projects.iter().collect();
        if !m.project_ordered {
            projects.sort_by_key(|(p, _)| {
                self.projects
                    .order
                    .iter()
                    .position(|id| id == &Id::new(&m.id, p))
                    .unwrap_or(usize::MAX)
            });
        }
        projects
    }
    fn project_root(&self, p: &Id) -> String {
        self.mach(&p.machine)
            .and_then(|m| m.projects.iter().find(|(name, _)| name == &p.name))
            .map(|(_, root)| root.clone())
            .unwrap_or_default()
    }
    pub(super) fn hide_project(&mut self, p: &Id) {
        self.projects.hidden.insert(p.clone());
        self.projects.changed.insert(p.clone());
        if self.project.as_ref() == Some(p) {
            let next = self
                .machines
                .iter()
                .flat_map(|m| {
                    self.ordered_projects(m)
                        .into_iter()
                        .map(|(name, _)| Id::new(&m.id, name))
                })
                .find(|p| !self.projects.hidden(p));
            self.set_project(next);
        }
        self.say("Project hidden; sessions keep running. Use [≡] to show it again.");
    }
    /// From a menu: Manage projects or the project's details, which are the way back themselves.
    pub(super) fn toggle_project(&mut self, p: &Id) {
        if self.projects.hidden.remove(p) {
            self.projects.changed.insert(p.clone());
            self.say(format!("{} shown", p.name));
        } else {
            self.hide_project(p);
            self.say(format!("{} hidden", p.name));
        }
    }
    pub(super) fn seed_project_orders(&mut self, core: &Core) {
        for machine in std::mem::take(&mut self.projects.seed_due) {
            let Some(m) = self.mach(&machine) else {
                continue;
            };
            if m.project_ordered || !m.can("project_order_v1") {
                continue;
            }
            let legacy = self.legacy_project_order(&machine);
            if legacy.is_empty()
                || self.tasks.iter().any(|(_, t)| {
                    matches!(t,
                Task::Act { machine: on, .. } if on == &machine)
                })
            {
                continue;
            }
            self.act_on(
                core,
                &machine,
                json!({"action":"project_order","legacy":legacy}),
                String::new(),
                Then::Nothing,
            );
        }
    }
    fn legacy_project_order(&self, machine: &str) -> Vec<String> {
        self.projects
            .order
            .iter()
            .filter(|p| p.machine == machine)
            .map(|p| p.name.clone())
            .collect()
    }
    pub(super) fn move_project(&mut self, core: &Core, p: &Id, project_id: Option<&str>, up: bool) {
        let Some(m) = self.mach(&p.machine) else {
            return;
        };
        if !m.can("project_order_v1") {
            return self.say("Project order unavailable: update the owner PCTL");
        }
        if let Some(why) = self.refused(&p.machine) {
            return self.say(why);
        }
        let Some(id) = project_id else {
            return self.say(
                "Project order unavailable: ambiguous project name or missing ID; reopen details",
            );
        };
        self.act_on(core, &p.machine,
            json!({"action":"project_order","project_id":id,"up":up,"legacy":self.legacy_project_order(&p.machine)}),
            "Project order saved".into(), Then::ProjectOrder);
    }
    fn project_manager_items(&self) -> Vec<(String, Act)> {
        let mut items = vec![("Add project…".into(), Act::Cell(Action::NewProject))];
        if self.project_result.is_some() {
            items.push(("Last project stop result…".into(), Act::ProjectResult));
        }
        for m in &self.machines {
            for (name, _) in self.ordered_projects(m) {
                let p = Id::new(&m.id, name);
                let mark = if self.projects.hidden(&p) {
                    "[ ]"
                } else {
                    "[●]"
                };
                let text = if self.multi() {
                    format!("{mark} {} / {name}", m.label)
                } else {
                    format!("{mark} {name}")
                };
                items.push((text, Act::ProjectRow(p)));
            }
        }
        items
    }
    pub(super) fn refresh_project_manager(&self, menu: &mut Modal) {
        if let Modal::Menu {
            title, items, sel, ..
        } = menu
            && title == "Manage projects"
        {
            let project = items.get(*sel).and_then(|(_, act)| match act {
                Act::ProjectRow(p) => Some(p.clone()),
                _ => None,
            });
            *items = self.project_manager_items();
            if let Some(project) = project {
                *sel = items
                    .iter()
                    .position(|(_, act)| matches!(act, Act::ProjectRow(p) if *p == project))
                    .unwrap_or(0);
            }
        }
    }
    pub(super) fn project_manager(&mut self) {
        let items = self.project_manager_items();
        self.modal = Some(Modal::Menu {
            title: "Manage projects".into(),
            items,
            x: 1,
            y: 1,
            sel: 0,
        });
    }
    pub(super) fn project_menu(&mut self, p: Id, x: u16, y: u16) {
        let mut items = vec![
            ("Documents…".into(), Act::Documents(p.clone())),
            (
                "Hide project (sessions keep running)".into(),
                Act::HideProject(p.clone()),
            ),
            (
                "Manage this project…".into(),
                Act::ProjectDetails(p.clone()),
            ),
            ("Manage projects…".into(), Act::Projects),
            ("New tab".into(), Act::NewTab(p.clone())),
        ];
        // A computer whose pctl predates them is not offered them.
        if self.mach(&p.machine).is_some_and(|m| m.can("admin_v1")) {
            items.push((
                "Rename project…".into(),
                Act::RenameProject(p.clone(), None),
            ));
            items.push((
                "Remove project…".into(),
                Act::RemoveProject(p.clone(), None),
            ));
        }
        self.modal = Some(Modal::Menu {
            title: p.name.clone(),
            items,
            x,
            y,
            sel: 0,
        });
    }
    /// A project this app renamed: what this app keeps of it by name follows (its tabs, place,
    /// visibility and fold), and it stays on screen. Other devices keep theirs under the old name.
    pub(super) fn project_renamed(&mut self, old: &Id, new: Id) {
        if let Some(t) = self.tabs.remove(old) {
            self.tabs.insert(new.clone(), t);
        }
        if let Some(l) = self.legacy.remove(old) {
            self.legacy.insert(new.clone(), l);
        }
        for set in [&mut self.collapsed, &mut self.open_stopped] {
            if set.remove(old) {
                set.insert(new.clone());
            }
        }
        self.projects.rename(old, &new);
        if self.project.as_ref() == Some(old) {
            self.project = Some(new);
        }
        self.save_soon();
    }
    pub(super) fn inspect_project(
        &mut self,
        core: &Core,
        p: Id,
        restore: Option<(u16, u16, usize)>,
    ) {
        if p.machine.is_empty() {
            let result = bridge::act_as(
                core,
                &self.actor,
                &json!({"action":"project_info", "project":p.name}),
            );
            let status = match result {
                Ok(v) => v["path_status"]
                    .as_str()
                    .unwrap_or("Path unverified")
                    .into(),
                Err(e) => format!("Path unverified: {e:#}"),
            };
            self.project_details(p, status);
        } else if let Some(why) = self.refused(&p.machine) {
            self.project_details(p, format!("Host unavailable; path unverified: {why}"));
        } else {
            let request = crate::id();
            self.project_check = Some(request.clone());
            self.modal = Some(Modal::Menu {
                title: format!("Checking {} on {}…", p.name, self.label(&p.machine)),
                items: vec![("Back".into(), Act::ProjectsBack)],
                x: 1,
                y: 1,
                sel: 0,
            });
            if let Some(rx) = self.request(
                &p.machine,
                json!({"op":"act","action":"project_info","project":p.name}),
                Some(ACT_WITHIN),
            ) {
                self.tasks
                    .push((rx, Task::ProjectInfo(p, request, restore)));
            } else {
                self.project_details(p, "Host unavailable; path unverified".into());
            }
        }
    }
    pub(super) fn project_details(&mut self, p: Id, status: String) {
        let shown = !self.projects.hidden(&p);
        let project_id = self
            .mach(&p.machine)
            .filter(|m| {
                m.projects
                    .iter()
                    .filter(|(name, _)| name == &p.name)
                    .count()
                    == 1
            })
            .and_then(|m| m.project_ids.get(&p.name))
            .cloned();
        self.modal = Some(Modal::Menu {
            title: format!("{} · {}", p.name, self.label(&p.machine)),
            items: vec![
                (
                    format!("Root: {}", self.project_root(&p)),
                    Act::ProjectRecheck(p.clone()),
                ),
                (status, Act::ProjectRecheck(p.clone())),
                (
                    if shown { "● Shown" } else { "○ Hidden" }.into(),
                    Act::ProjectVisibility(p.clone()),
                ),
                (
                    "Move up".into(),
                    Act::ProjectOrder(p.clone(), project_id.clone(), true),
                ),
                (
                    "Move down".into(),
                    Act::ProjectOrder(p.clone(), project_id, false),
                ),
                (
                    "Reconnect root… (does not repair session cwd)".into(),
                    Act::ProjectRoot(p.clone()),
                ),
                (
                    "Stop all project sessions… (keep files/records)".into(),
                    Act::StopProject(p),
                ),
                ("Back to projects".into(), Act::ProjectsBack),
            ],
            x: 1,
            y: 1,
            sel: 2,
        });
    }
    /// Pick a new project's folder from a list of the folders there (`folder_list`, on the computer
    /// that will hold it): the form waits aside. The list starts at the folder typed, else at the
    /// folder of a project already there, else at `/`.
    pub(super) fn browse_folder(&mut self, core: &Core) {
        let Some(Modal::Form(f)) = self.modal.take() else {
            return;
        };
        let typed = f.fields[1].value.trim().to_string();
        let start = if typed.is_empty() {
            self.mach(&f.on)
                .and_then(|m| m.projects.first())
                .and_then(|(_, root)| std::path::Path::new(root).parent())
                .map_or("/".to_string(), |p| p.to_string_lossy().into_owned())
        } else {
            typed
        };
        self.folder_form = Some(f);
        self.list_folder(core, &start);
    }
    pub(super) fn list_folder(&mut self, core: &Core, path: &str) {
        let on = self
            .folder_form
            .as_ref()
            .map(|f| f.on.clone())
            .unwrap_or_default();
        if on.is_empty() {
            let answer = core.folder_list(path);
            return self.folder_menu(answer);
        }
        let ask = json!({"op": "folder_list", "path": path});
        match self.request(&on, ask, Some(ACT_WITHIN)) {
            Some(rx) => self.tasks.push((rx, Task::Folders(on))),
            None => self.folder_back(Some(format!("{} is not reachable", self.label(&on))), None),
        }
    }
    /// The folders of one folder: take it, go up, or go into one.
    pub(super) fn folder_menu(&mut self, answer: Result<Value>) {
        let v = match answer {
            Ok(v) => v,
            Err(e) => return self.folder_back(Some(format!("{e:#}")), None),
        };
        let dir = v["path"].as_str().unwrap_or("/").to_string();
        let mut items = vec![(format!("✓ Use {dir}"), Act::FolderUse(dir.clone()))];
        if let Some(up) = std::path::Path::new(&dir).parent() {
            items.push((
                "../".into(),
                Act::FolderOpen(up.to_string_lossy().into_owned()),
            ));
        }
        for e in v["entries"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|e| e["dir"] == true)
        {
            let name = e["name"].as_str().unwrap_or_default();
            let path = e["link"].as_str().map_or_else(
                || {
                    std::path::Path::new(&dir)
                        .join(name)
                        .to_string_lossy()
                        .into_owned()
                },
                String::from,
            );
            items.push((format!("{name}/"), Act::FolderOpen(path)));
        }
        let on = self
            .folder_form
            .as_ref()
            .map(|f| f.on.clone())
            .unwrap_or_default();
        self.modal = Some(Modal::Menu {
            title: format!("A folder on {}", self.label(&on)),
            items,
            x: 1,
            y: 1,
            sel: 0,
        });
    }
    /// Back to the new project's form, with the folder picked or why the list failed.
    pub(super) fn folder_back(&mut self, error: Option<String>, folder: Option<String>) {
        let Some(mut f) = self.folder_form.take() else {
            return;
        };
        if let Some(folder) = folder {
            f.fields[1].value = folder;
            f.fields[1].at = line::END;
        }
        if let Some(e) = error {
            f.error = e;
        }
        self.modal = Some(Modal::Form(f));
    }
    /// Ask for a new name of the project or session `asked` names; the box starts with the old one.
    pub(super) fn name_form(&mut self, asked: Act) {
        let (Act::RenameProject(x, _) | Act::RenameSession(x, _)) = &asked else {
            return;
        };
        if let Some(why) = self.refused(&x.machine) {
            return self.say(why);
        }
        self.modal = Some(Modal::Form(Box::new(Form {
            request: crate::id(),
            root: None,
            fields: vec![Field {
                label: "New name",
                value: x.name.clone(),
                at: line::END,
                choices: &[],
                hint: "letters, digits, '-', '_' or '.'",
            }],
            focus: 0,
            error: String::new(),
            existing: None,
            busy: false,
            rename: Some(asked),
            on: String::new(),
        })));
    }
    /// Removing a project asks once, saying what goes and what stays.
    pub(super) fn confirm_project_remove(&mut self, p: Id) {
        let seen: Vec<String> = self
            .agents
            .iter()
            .filter(|a| a.project_id() == p)
            .map(|a| a.name.clone())
            .collect();
        let sessions = seen.len();
        let docs = self
            .docs
            .iter()
            .filter(|d| d.machine == p.machine && d.project == p.name)
            .count();
        self.modal = Some(Modal::Confirm {
            scroll: 0,
            text: format!(
                "Remove project {} (on {})? {sessions} sessions end; their conversations and worktrees are kept. {docs} documents leave the lists. The folder is untouched.",
                p.name,
                self.label(&p.machine)
            ),
            button: "Remove project",
            act: Act::RemoveProject(p, Some(seen)),
        });
    }
    pub(super) fn root_form(&mut self, p: Id) {
        self.modal = Some(Modal::Form(Box::new(Form {
            request: crate::id(),
            root: Some(p.clone()),
            fields: vec![Field {
                label: "New root",
                value: self.project_root(&p),
                at: line::END,
                choices: &[],
                hint: "Absolute folder on this host; existing session cwd/argv/conversations are NOT repaired",
            }],
            focus: 0,
            error: String::new(),
            existing: None,
            busy: false,
            rename: None,
            on: String::new(),
        })));
    }
    pub(super) fn show_project_result(&mut self) {
        let Some((p, result)) = &self.project_result else {
            return;
        };
        self.modal = Some(Modal::Confirm {
            scroll: 0,
            text: format!(
                "Project stop result — {} on {}: {result} Up/Down scrolls the result.",
                p.name,
                self.label(&p.machine)
            ),
            button: "Back to projects",
            act: Act::Projects,
        });
    }
    pub(super) fn project_stop_result(&mut self, p: Id, result: String) {
        self.project_result = Some((p, result));
        if self.modal.is_none() {
            self.show_project_result();
        } else {
            self.say("Project stop finished; [≡] → Last project stop result has the full outcome");
        }
    }
    pub(super) fn confirm_project_stop(&mut self, p: Id) {
        if self.tasks.iter().any(|(_, t)| {
            matches!(
                t,
                Task::Act {
                    then: Then::ProjectStop(..),
                    ..
                }
            )
        }) {
            self.say("A project stop is still in progress; review its result before another stop");
            return;
        }
        let runs: Vec<_> = self
            .project_agents(&p)
            .into_iter()
            .filter(|a| a.running())
            .filter_map(|a| a.run.clone().map(|run| (a.name.clone(), run)))
            .collect();
        if runs.is_empty() {
            self.say("No running project sessions to stop");
            return;
        }
        let names = runs
            .iter()
            .map(|(n, r)| format!("{n} (run {r})"))
            .collect::<Vec<_>>()
            .join(", ");
        self.modal = Some(Modal::Confirm {
            scroll: 0,
            text: format!(
                "Stop these sessions of {} on {}: {}? Directories, registration and conversation/session records stay. No deletion requested. New/replacement runs are not stopped. Up/Down scrolls this list.",
                p.name,
                self.label(&p.machine),
                names
            ),
            button: "Stop sessions",
            act: Act::StopProjectRuns(p, runs),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unrelated_saves_preserve_other_viewer_preferences_and_own_intent_is_once() {
        let mut a = Preferences::default();
        let b = Preferences::default();
        let p = Id::new("", "alpha");
        a.hidden.insert(p.clone());
        a.changed.insert(p.clone());
        let saved = a.merged(&Value::Null);
        a.saved();
        assert_eq!(b.merged(&saved), saved);
        // A later viewer deliberately restores alpha. A's old edit must never replay.
        let restored = json!({"hidden":[],"order":[["", "beta"], ["", "alpha"]]});
        assert_eq!(a.merged(&restored), restored);
        assert!(
            a.hidden(&p),
            "persisted preferences do not move another live viewer"
        );
    }
    #[test]
    fn visibility_edits_merge_per_project_without_losing_order() {
        let mut a = Preferences::default();
        let alpha = Id::new("", "alpha");
        a.changed.insert(alpha.clone());
        a.hidden.insert(alpha);
        let disk = json!({"hidden":[["remote", "beta"]], "order":[["remote", "beta"]]});
        let merged = a.merged(&disk);
        assert_eq!(ids(&merged["hidden"]).len(), 2);
        assert_eq!(merged["order"], disk["order"]);
    }
}
