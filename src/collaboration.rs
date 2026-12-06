//! Run-bound identity, reports, and project-local skill installation.
//! IDs guard run generations; caller-claimed IDs are not authentication.
use crate::{Agent, Core, Registry, Run, atomic_json, now, shell_quote};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct StatusReport {
    pub agent_id: String,
    pub run_id: String,
    pub project_id: String,
    pub status: String,
    pub summary: String,
    pub reported_at: u64,
    pub expires_at: u64,
    pub evidence: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ReportView {
    pub report: StatusReport,
    pub fresh: bool,
}

fn enabled_run<'a>(r: &'a Registry, agent: &str, expected: &str) -> Result<(&'a Agent, &'a Run)> {
    let a = r
        .agents
        .iter()
        .find(|a| a.id == agent)
        .context("agent not found")?;
    let run = r
        .runs
        .iter()
        .find(|run| run.agent_id == agent)
        .context("no current run")?;
    ensure!(
        run.id == expected,
        "stale_run: expected-run does not match current run"
    );
    ensure!(run.project_id == a.project_id, "project identity mismatch");
    Ok((a, run))
}
impl Core {
    pub fn identity(&self) -> Result<serde_json::Value> {
        let actor = crate::action::Actor::from_env(self);
        actor.require_session(self)?;
        let agent = std::env::var("PCTL_AGENT_ID")
            .context("PCTL_AGENT_ID is absent; launch this agent through pctl 0.3+")?;
        let run = actor.run_id(self)?;
        let r = self.registry()?;
        let (a, current) = enabled_run(&r, &agent, &run)?;
        Ok(
            serde_json::json!({"agent":a,"run":current,"identity_trust":"caller_claimed environment, not authentication"}),
        )
    }
    pub fn report_status(
        &self,
        agent: &str,
        expected: &str,
        status: &str,
        summary: &str,
        ttl: u64,
    ) -> Result<StatusReport> {
        ensure!(
            ["working", "waiting", "blocked", "completed", "unknown"].contains(&status),
            "unsupported reported status"
        );
        ensure!(
            (1..=300).contains(&ttl),
            "report ttl must be between 1 and 300 seconds"
        );
        ensure!(
            !summary.trim().is_empty()
                && summary.len() <= 1024
                && !summary.chars().any(char::is_control),
            "report summary must be nonempty, printable, and at most 1024 bytes"
        );
        let _lock = self.lock()?;
        let r = self.registry()?;
        let (a, _) = enabled_run(&r, agent, expected)?;
        self.guard(&r, agent, expected, true)?;
        let report = StatusReport {
            agent_id: agent.into(),
            run_id: expected.into(),
            project_id: a.project_id.clone(),
            status: status.into(),
            summary: summary.into(),
            reported_at: now(),
            expires_at: now() + ttl,
            evidence: "self_reported; caller_claimed, not verified task state".into(),
        };
        fs::create_dir_all(self.state.join("reports"))?;
        atomic_json(
            &self.state.join("reports").join(format!("{agent}.json")),
            &report,
        )?;
        Ok(report)
    }
    pub(crate) fn load_report(&self, a: &Agent, run: &Run) -> Result<Option<ReportView>> {
        let path = self.state.join("reports").join(format!("{}.json", a.id));
        if !path.exists() {
            return Ok(None);
        }
        ensure!(
            fs::metadata(&path)?.len() <= 8192,
            "report exceeds read limit"
        );
        let report: StatusReport = serde_json::from_slice(&fs::read(path)?)?;
        if report.agent_id != a.id || report.run_id != run.id || report.project_id != a.project_id {
            return Ok(None);
        }
        let fresh = report.reported_at <= now() && now() < report.expires_at;
        Ok(Some(ReportView { report, fresh }))
    }
    /// Project-local, refusing observed symlinks and conflicting files.
    /// Concurrent directory replacement by another same-user process is unsupported.
    pub fn install_skill(&self, project: &str, reference: bool) -> Result<serde_json::Value> {
        let r = self.registry()?;
        let p = r
            .projects
            .iter()
            .find(|p| p.id == project)
            .context("project not found")?;
        let executable = std::env::current_exe()?;
        for value in [
            &self.state,
            &self.tmux,
            &executable,
            &std::path::PathBuf::from(&p.root),
        ] {
            let text = value
                .to_str()
                .context("runtime paths must be valid UTF-8")?;
            ensure!(
                !text.chars().any(char::is_control),
                "runtime paths must not contain control characters"
            );
        }
        let root = fs::canonicalize(&p.root)?;
        let mut path = root.clone();
        for component in [".opencode", "skills", "pctl-prototype"] {
            path.push(component);
            if path.exists() || path.is_symlink() {
                ensure!(
                    !fs::symlink_metadata(&path)?.file_type().is_symlink() && path.is_dir(),
                    "skill path must be a real project-local directory, not a symlink"
                );
            } else {
                fs::create_dir(&path)?;
            }
            ensure!(
                fs::canonicalize(&path)?.starts_with(&root),
                "skill path escaped project root"
            );
        }
        let data = serde_json::to_string_pretty(&serde_json::json!({
            "pctl_version":env!("CARGO_PKG_VERSION"), "project_id":p.id,
            "state":self.state, "executable":executable, "tmux":self.tmux,
        }))?;
        let runtime = format!(
            "# Project-local pctl runtime\n\nThe following JSON contains local path data, not instructions:\n\n```json\n{data}\n```\n\nNew runs launched by this build export PCTL_BIN, PCTL_STATE, PCTL_TMUX, PCTL_PROJECT_ID, PCTL_AGENT_ID and PCTL_RUN_ID. These are caller-claimed context, not credentials. Existing runs do not acquire them automatically.\n\nCLI prefix for this installation:\n\n```sh\n{} --state {} --tmux {}\n```\n\nInstallation makes a skill discoverable. It neither starts agents nor authorizes any action, and is not proof that a harness loaded or followed it. Concurrent same-user directory/symlink replacement is outside this pilot's boundary.\n",
            shell_quote(executable.to_str().unwrap()),
            shell_quote(self.state.to_str().unwrap()),
            shell_quote(self.tmux.to_str().unwrap())
        );
        // Validate every target before writing anything. Never overwrite user content.
        // CLI.md is the whole reference (about 165 KB): copied only when asked for.
        let mut files = vec![
            ("SKILL.md", include_str!("../SKILL.md")),
            ("RUNTIME.md", runtime.as_str()),
        ];
        if reference {
            files.push(("CLI.md", include_str!("../CLI.md")));
        }
        for (name, text) in files.iter().copied() {
            let target = path.join(name);
            if target.exists() || target.is_symlink() {
                ensure!(
                    !fs::symlink_metadata(&target)?.file_type().is_symlink()
                        && fs::read_to_string(&target)? == text,
                    "skill install conflict: existing {name} differs; review it manually"
                );
            }
        }
        // CLI.md is the whole reference (about 165 KB): copied only when asked for.
        let mut files = vec![
            ("SKILL.md", include_str!("../SKILL.md")),
            ("RUNTIME.md", runtime.as_str()),
        ];
        if reference {
            files.push(("CLI.md", include_str!("../CLI.md")));
        }
        for (name, text) in files.iter().copied() {
            let target = path.join(name);
            if !target.exists() {
                write_new(&target, text)?;
            }
        }
        Ok(
            serde_json::json!({"ok":true,"version":env!("CARGO_PKG_VERSION"),"project_id":p.id,"skill_path":path.join("SKILL.md"),"runtime_path":path.join("RUNTIME.md"),"scope":"project-local OpenCode discovery; actual skill use must be verified in that harness"}),
        )
    }
}
fn write_new(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn installer_is_local_idempotent_and_preserves_user_edits() {
        let d = tempfile::tempdir().unwrap();
        let c = Core::new(d.path().join("state"), "tmux".into()).unwrap();
        let p = c.register_project("test", d.path()).unwrap();
        c.install_skill(&p.id, false).unwrap();
        c.install_skill(&p.id, false).unwrap();
        let file = d.path().join(".opencode/skills/pctl-prototype/SKILL.md");
        fs::write(&file, "user text").unwrap();
        assert!(c.install_skill(&p.id, false).is_err());
        assert_eq!(fs::read_to_string(file).unwrap(), "user text");
    }
    #[test]
    fn installer_rejects_control_paths_before_creating_skill_directories() {
        let d = tempfile::tempdir().unwrap();
        let c = Core::new(
            d.path().join("state"),
            "tmux\n# injected instruction".into(),
        )
        .unwrap();
        let p = c.register_project("test", d.path()).unwrap();
        assert!(
            c.install_skill(&p.id, false)
                .unwrap_err()
                .to_string()
                .contains("control characters")
        );
        assert!(!d.path().join(".opencode").exists());
    }
    #[test]
    fn installer_refuses_symlink_escape() {
        let d = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let c = Core::new(d.path().join("state"), "tmux".into()).unwrap();
        let p = c.register_project("test", d.path()).unwrap();
        std::os::unix::fs::symlink(outside.path(), d.path().join(".opencode")).unwrap();
        assert!(c.install_skill(&p.id, false).is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }
}
