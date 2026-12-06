use super::{
    Sessions, field,
    harness::{self, Screen},
    launch, storage,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

fn cache(id: &str) -> Result<std::path::PathBuf> {
    Ok(storage::root()?.join(id).join("screen.json"))
}
pub(super) fn has_cache(id: &str) -> Result<bool> {
    Ok(cache(id)?.try_exists()?)
}
pub(super) fn screen_is_open(
    id: &str,
    conversation: Option<&str>,
    sessions: &Sessions,
) -> Result<bool> {
    let agents = sessions.agents()?;
    for agent in &agents {
        if (agent["name"] == format!("task-{}", &id[..8])
            || conversation.is_some_and(|c| super::conversation(agent) == Some(c)))
            && !sessions.is_shell(agent)?
        {
            return Ok(true);
        }
    }
    let path = cache(id)?;
    let saved: Value = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let terminal = field(&saved, "terminal")?;
    if let Some(agent) = agents.iter().find(|a| a["terminal_id"] == terminal) {
        return Ok(!sessions.is_shell(agent)?);
    }
    let panes = sessions.client.rpc("pane.list", json!({}))?;
    if let Some(pane) = panes["panes"]
        .as_array()
        .context("missing Herdr panes")?
        .iter()
        .find(|p| p["terminal_id"] == terminal)
    {
        let current = sessions
            .client
            .rpc("pane.get", json!({"pane_id":field(pane,"pane_id")?}))?;
        return Ok(!sessions.is_shell(&current["pane"])?);
    }
    std::fs::remove_file(path)?;
    Ok(false)
}

pub fn read(id: &str) -> Result<()> {
    use std::io::IsTerminal;
    let record = storage::record(id)?;
    let turn = record.turn().context("task has no turn")?;
    let path = storage::directory(id, turn.attempt, turn.n)?.join("stream.jsonl");
    if !std::io::stdout().is_terminal() {
        for line in super::board::log(id, 100000)? {
            println!("{line}");
        }
        return Ok(());
    }
    ensure!(path.exists(), "stream has not started yet");
    let status = mdv::process::command("less")
        .args(["+F", "--"])
        .arg(&path)
        .env("LESSSECURE", "1")
        .env("LESSHISTFILE", "-")
        .status()?;
    ensure!(status.success(), "read-only pager exited unsuccessfully");
    Ok(())
}
pub fn take(id: &str) -> Result<Value> {
    let _guard = storage::turn_lock(id, false)?
        .context("task has a running turn; cannot open its conversation")?;
    let record = storage::record(id)?;
    ensure!(
        !storage::busy(&record)?,
        "task has a running turn; cannot open its conversation"
    );
    let run = record.run().context("task has no run")?;
    let turn = record.turn().context("task has no turn")?;
    let conversation = turn
        .conversation
        .as_deref()
        .context("task has no resumable conversation")?;
    let sessions = Sessions::from_env()?;
    ensure!(
        !screen_is_open(id, Some(conversation), &sessions)?,
        "conversation is already open on a screen"
    );
    let (kind, argv) =
        match harness::get(&run.harness)?.screen(&run.model, &run.effort, conversation) {
            Screen::Managed { kind, args } => {
                let mut argv = vec![kind.to_owned()];
                argv.extend(args);
                (kind, argv)
            }
            Screen::Shell { kind, argv } => (kind, argv),
        };
    // The same door as every other start: the conversation's claim, then no live holder of it on
    // Herdr, on tmux or in any process.
    let range = 1..argv.len();
    let admitted = super::claim::admit(
        super::claim::On::Herdr(&sessions.client),
        kind,
        argv,
        range,
        Some(conversation),
        &mut Default::default(),
    )?;
    // One server lifetime: the create carries the launch, and nothing is typed.
    let server = sessions.client.server()?;
    let workspaces = sessions
        .client
        .rpc_at(&server, "workspace.list", json!({}))?;
    let matches: Vec<_> = workspaces["workspaces"]
        .as_array()
        .context("missing Herdr workspaces")?
        .iter()
        .filter(|w| w["label"] == record.task.project)
        .collect();
    ensure!(matches.len() <= 1, "ambiguous project workspace");
    let label = format!("Task {}", &id[..8]);
    let start = |create| launch::start(&sessions.client, &server, create, &admitted, None);
    let tab = if let Some(workspace) = matches.first() {
        start(launch::Create::Tab {
            workspace: field(workspace, "workspace_id")?,
            label: &label,
            cwd: &run.cwd,
            focus: true,
        })?
    } else {
        let created = start(launch::Create::Workspace {
            label: &record.task.project,
            cwd: &run.cwd,
            focus: true,
        })?;
        sessions.client.rpc_at(
            &server,
            "tab.rename",
            json!({"tab_id":field(&created["tab"],"tab_id")?,"label":label}),
        )?;
        created
    };
    let pane = field(&tab["root_pane"], "pane_id")?;
    let terminal = field(&tab["root_pane"], "terminal_id")?;
    let cache_path = cache(id)?;
    let temporary = cache_path.with_extension(uuid::Uuid::new_v4().to_string());
    storage::write_new(
        &temporary,
        &serde_json::to_vec(&json!({"terminal":terminal}))?,
    )?;
    std::fs::rename(temporary, cache_path)?;
    let name = format!("task-{}", &id[..8]);
    let came = launch::came_up(
        &sessions.client,
        &server,
        pane,
        terminal,
        kind,
        Instant::now() + Duration::from_secs(40),
    )?;
    ensure!(
        came == launch::Came::Up,
        "the harness did not start in the new tab ({came:?}); inspect it before retrying (`pctl herdr check`)"
    );
    sessions
        .client
        .rpc_at(&server, "agent.rename", json!({"target":pane,"name":name}))?;
    let observed = sessions
        .agents()?
        .into_iter()
        .find(|a| a["pane_id"] == pane)
        .and_then(|a| super::conversation(&a).map(str::to_owned));
    // Named and running on its conversation: holder checks see it from here.
    drop(admitted);
    let result = json!({"id":id,"requested_conversation":conversation,"conversation":observed,"tab":tab["tab"]["tab_id"],"pane":pane,"name":name});
    println!("{}", serde_json::to_string(&result)?);
    while screen_is_open(id, Some(conversation), &sessions)? {
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(result)
}
