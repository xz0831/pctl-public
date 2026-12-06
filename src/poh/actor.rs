use super::{Roster, Sessions};
use anyhow::{Context, Result};
use serde_json::Value;

enum Identity {
    Run,
    Herdr,
    Tmux,
    Person,
}

pub fn caller(_agents: &[Value]) -> Result<String> {
    let choices = [
        (Identity::Run, std::env::var("PCTL_RUN").ok()),
        (Identity::Herdr, std::env::var("HERDR_PANE_ID").ok()),
        (Identity::Tmux, std::env::var("PCTL_AGENT_ID").ok()),
        (Identity::Person, Some("person".into())),
    ];
    let (kind, value) = choices
        .into_iter()
        .find(|(_, v)| v.as_ref().is_some_and(|v| !v.is_empty()))
        .context("caller identity")?;
    let value = value.context("caller identity")?;
    match kind {
        Identity::Herdr => super::client::Client::from_env()?
            .proven_caller()?
            .context("Herdr caller pane ancestry is not proven"),
        Identity::Run => Ok(format!("run:{value}")),
        Identity::Tmux | Identity::Person => Ok(value),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Person,
    Main,
    Run,
    Agent,
}
pub(super) struct InboxActor {
    pub name: String,
    pub project: Option<String>,
    role: Role,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InboxAction {
    Ask,
    Answer,
    Withdraw,
    Delegate,
    Applied,
    ProjectRoot,
}
#[derive(Clone, Copy)]
enum Scope {
    Project,
    Delegated,
    Author,
    Any,
}
const INBOX_RULES: &[(InboxAction, Role, Scope)] = &[
    (InboxAction::ProjectRoot, Role::Person, Scope::Any),
    (InboxAction::ProjectRoot, Role::Main, Scope::Any),
    (InboxAction::ProjectRoot, Role::Agent, Scope::Any),
    (InboxAction::Ask, Role::Main, Scope::Project),
    (InboxAction::Ask, Role::Run, Scope::Project),
    (InboxAction::Answer, Role::Person, Scope::Any),
    (InboxAction::Answer, Role::Main, Scope::Delegated),
    (InboxAction::Answer, Role::Run, Scope::Delegated),
    (InboxAction::Answer, Role::Agent, Scope::Delegated),
    (InboxAction::Withdraw, Role::Person, Scope::Any),
    (InboxAction::Withdraw, Role::Main, Scope::Author),
    (InboxAction::Withdraw, Role::Run, Scope::Author),
    (InboxAction::Withdraw, Role::Agent, Scope::Author),
    (InboxAction::Delegate, Role::Person, Scope::Any),
    (InboxAction::Applied, Role::Main, Scope::Project),
    (InboxAction::Applied, Role::Run, Scope::Author),
    (InboxAction::Applied, Role::Agent, Scope::Author),
];

pub(super) fn authorize(
    actor: &InboxActor,
    action: InboxAction,
    project: &str,
    author: Option<&str>,
    roster: &Roster,
) -> Result<()> {
    let allowed = INBOX_RULES.iter().any(|(verb, role, scope)| {
        *verb == action
            && *role == actor.role
            && match scope {
                Scope::Any => true,
                Scope::Project => actor.project.as_deref() == Some(project),
                Scope::Author => author == Some(actor.name.as_str()),
                Scope::Delegated => roster.delegates.get(project) == Some(&actor.name),
            }
    });
    anyhow::ensure!(
        allowed,
        "{}",
        match action {
            InboxAction::ProjectRoot =>
                "headless task runs may not change project roots; use the person or a registered agent session",
            InboxAction::Ask => "only a project's main or an active run may file an ask for it",
            InboxAction::Answer =>
                "answer requires the person or a delegate named by the person for this project",
            InboxAction::Withdraw => "only the asker or the person may withdraw an item",
            InboxAction::Delegate => "only the person may grant or revoke a delegate",
            InboxAction::Applied =>
                "only the asker or the current project main may record an applied answer",
        }
    );
    Ok(())
}

pub(super) fn root(
    roster: &Roster,
    sessions: Option<&Sessions>,
    agents: &[Value],
    caller: Option<super::projects::RootCaller>,
) -> Result<InboxActor> {
    if let Some(run) = std::env::var_os("PCTL_RUN") {
        return Ok(InboxActor {
            name: format!("run:{}", run.to_string_lossy()),
            project: None,
            role: Role::Run,
        });
    }
    match caller {
        Some(super::projects::RootCaller::Person(name)) => Ok(InboxActor {
            name,
            project: None,
            role: Role::Person,
        }),
        Some(super::projects::RootCaller::Agent(name)) => Ok(InboxActor {
            name,
            project: None,
            role: Role::Agent,
        }),
        None => inbox(roster, sessions, agents),
    }
}

pub(super) fn inbox(
    roster: &Roster,
    sessions: Option<&Sessions>,
    agents: &[Value],
) -> Result<InboxActor> {
    if let Ok(run) = std::env::var("PCTL_RUN") {
        let (id, attempt) = run.split_once('/').context("invalid run identity")?;
        let task = roster.tasks.get(id).context("unknown run identity")?;
        anyhow::ensure!(
            task.run().is_some_and(|r| r.attempt.to_string() == attempt)
                && task.turn().is_some_and(|t| t.ended.is_none()),
            "run is no longer active"
        );
        return Ok(InboxActor {
            name: format!("run:{run}"),
            project: Some(task.task.project.clone()),
            role: Role::Run,
        });
    }
    if let Some(name) = super::client::Client::available_caller()? {
        return Ok(herdr_actor(roster, &name));
    }
    if sessions.is_none() && std::env::var_os("PCTL_AGENT_ID").is_some() {
        let me = super::tasks::legacy(&["session", "whoami"])?;
        let name = me["name"].as_str().context("legacy caller name")?;
        let row = super::tasks::legacy(&["session", "get", name])?;
        return Ok(InboxActor {
            name: name.to_owned(),
            project: row["project"].as_str().map(str::to_owned),
            role: if row["project_main"] == true {
                Role::Main
            } else {
                Role::Agent
            },
        });
    }
    if let Ok(pane) = std::env::var("HERDR_PANE_ID") {
        if agents
            .iter()
            .any(|a| a["pane_id"] == pane && a["agent"].as_str().is_some())
        {
            anyhow::bail!("Herdr caller pane ancestry is not proven");
        }
        let sessions = sessions.context("Herdr caller requires its runtime")?;
        anyhow::ensure!(
            sessions.is_shell(&serde_json::json!({"pane_id":pane} ))?,
            "unrecognized caller pane; cannot assume it is the person"
        );
    } else if std::env::var_os("PCTL_AGENT_ID").is_some() {
        anyhow::bail!("legacy agent identity requires the tmux runtime");
    }
    Ok(InboxActor {
        name: "person".into(),
        project: None,
        role: Role::Person,
    })
}

fn herdr_actor(roster: &Roster, name: &str) -> InboxActor {
    let project = roster
        .entries
        .get(name)
        .filter(|e| e.closed.is_none())
        .map(|e| e.project.clone());
    let main = project
        .as_deref()
        .and_then(|p| super::inbox::main(roster, p))
        .is_some_and(|m| m == name);
    InboxActor {
        name: name.into(),
        project,
        role: if main { Role::Main } else { Role::Agent },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inbox_authority_follows_actor_project_author_and_person_grant() {
        let mut roster = Roster::default();
        let person = InboxActor {
            name: "person".into(),
            project: None,
            role: Role::Person,
        };
        let run = InboxActor {
            name: "run:example/1".into(),
            project: Some("my-project".into()),
            role: Role::Run,
        };
        let other = InboxActor {
            name: "other-main".into(),
            project: Some("other-project".into()),
            role: Role::Main,
        };
        let namesake = InboxActor {
            name: "person".into(),
            project: None,
            role: Role::Agent,
        };
        assert!(authorize(&person, InboxAction::Ask, "my-project", None, &roster).is_err());
        assert!(authorize(&run, InboxAction::Ask, "my-project", None, &roster).is_ok());
        assert!(authorize(&run, InboxAction::Ask, "other-project", None, &roster).is_err());
        assert!(authorize(&other, InboxAction::Ask, "my-project", None, &roster).is_err());
        assert!(
            authorize(
                &run,
                InboxAction::Withdraw,
                "my-project",
                Some(&run.name),
                &roster
            )
            .is_ok()
        );
        assert!(
            authorize(
                &other,
                InboxAction::Withdraw,
                "my-project",
                Some(&run.name),
                &roster
            )
            .is_err()
        );
        assert!(
            authorize(
                &person,
                InboxAction::Withdraw,
                "my-project",
                Some(&run.name),
                &roster
            )
            .is_ok()
        );
        assert!(
            authorize(
                &namesake,
                InboxAction::Delegate,
                "my-project",
                None,
                &roster
            )
            .is_err()
        );
        assert!(authorize(&namesake, InboxAction::Answer, "my-project", None, &roster).is_err());
        assert!(authorize(&run, InboxAction::Answer, "my-project", None, &roster).is_err());
        roster
            .delegates
            .insert("my-project".into(), run.name.clone());
        assert!(authorize(&run, InboxAction::Answer, "my-project", None, &roster).is_ok());
        assert!(authorize(&run, InboxAction::Answer, "other-project", None, &roster).is_err());
    }
}
