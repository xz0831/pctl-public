//! Deliberate project roots shared by task admission, access profiles and control files.
use super::{
    Sessions, actor, now,
    roster::{Event, LockedLog, Log, Roster},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub fn name_lock(name: &str) -> Result<std::fs::File> {
    let file = name_lock_file(name)?;
    fs2::FileExt::try_lock_exclusive(&file).context("session name is being admitted")?;
    Ok(file)
}
/// Waits for the admission lock instead of refusing: a second restore of the same name runs after
/// the first and finds it live. It gives up after `claim::LOCK_WAIT` and names the holder.
pub fn name_lock_wait(name: &str) -> Result<std::fs::File> {
    let mut file = name_lock_file(name)?;
    super::claim::lock_bounded(
        &mut file,
        &format!("session {name}"),
        super::claim::LOCK_WAIT,
    )?;
    Ok(file)
}
fn name_lock_file(name: &str) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    crate::validate_name(name)?;
    let folder = super::roster::path()?
        .parent()
        .context("ledger parent")?
        .join("starting");
    super::storage::private_dir(&folder)?;
    use sha2::{Digest, Sha256};
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .mode(0o600)
        .open(folder.join(format!("{:x}", Sha256::digest(name.as_bytes()))))?;
    Ok(file)
}

pub(crate) fn explicit_state_path() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let args: Vec<_> = std::env::args_os().collect();
    args.iter()
        .enumerate()
        .skip(1)
        .take_while(|(_, arg)| arg.as_os_str() != "--")
        .find_map(|(index, arg)| {
            if arg == "--state" {
                args.get(index + 1).map(PathBuf::from)
            } else {
                arg.as_bytes()
                    .strip_prefix(b"--state=")
                    .map(|path| PathBuf::from(std::ffi::OsStr::from_bytes(path)))
            }
        })
        .or_else(|| std::env::var_os("PCTL_STATE").map(PathBuf::from))
}

pub(crate) fn state_path() -> PathBuf {
    explicit_state_path().unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/state/pctl")
    })
}

pub fn registry() -> Result<Value> {
    match std::fs::read(state_path().join("registry.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("tmux registry"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(json!({"projects":[],"agents":[],"runs":[]}))
        }
        Err(e) => Err(e.into()),
    }
}

pub(super) fn main_target(roster: &Roster, project: &str) -> Result<Option<Value>> {
    let tmux = if registry()?["agents"]
        .as_array()
        .is_some_and(|agents| !agents.is_empty())
    {
        super::tasks::legacy(&["session", "list", "--project", project, "--full"])?
    } else {
        json!([])
    };
    let mut live = Vec::new();
    for mut row in tmux
        .as_array()
        .context("tmux session list")?
        .iter()
        .cloned()
    {
        if row["process"] == "running" {
            row["runtime"] = json!("tmux");
            live.push(row);
        }
    }
    for mut row in Sessions::list_if_running()? {
        if row["state"] == "live" && row["project"] == project {
            if row["cwd"].is_null()
                && let Some(root) = roster.projects.get(project)
            {
                row["cwd"] = json!(root);
            }
            live.push(row);
        }
    }
    if let Some(name) = roster.mains.get(project) {
        let named: Vec<_> = live.iter().filter(|row| row["name"] == *name).collect();
        if named.len() == 1 {
            return Ok(Some(named[0].clone()));
        }
        if named.len() > 1 {
            eprintln!("hold notice for {project}: named main {name} is live on both runtimes");
            return Ok(None);
        }
    }
    let mains: Vec<_> = live
        .iter()
        .filter(|row| {
            row["project_main"] == true || (row["runtime"] == "herdr" && row["role"] == "main")
        })
        .collect();
    if mains.len() > 1 {
        eprintln!(
            "hold notice for {project}: multiple live mains; name one with pctl project main"
        );
        return Ok(None);
    }
    if let Some(main) = mains.first() {
        return Ok(Some((*main).clone()));
    }
    eprintln!("hold notice for {project}: no live project main; name one with pctl project main");
    Ok(None)
}

fn legacy_main(project: &str) -> Result<Option<PathBuf>> {
    let registry = registry()?;
    let Some(p) = registry["projects"]
        .as_array()
        .and_then(|ps| ps.iter().find(|p| p["name"] == project))
    else {
        return Ok(None);
    };
    let agents = registry["agents"]
        .as_array()
        .context("tmux registry agents")?;
    let candidates: Vec<_> = agents
        .iter()
        .filter(|a| {
            a["project_id"] == p["id"]
                && if p["main_agent_id"].as_str().is_some() {
                    a["id"] == p["main_agent_id"]
                } else {
                    a["name"].as_str().is_some_and(|n| n.ends_with("-main"))
                }
        })
        .collect();
    ensure!(
        candidates.len() <= 1,
        "ambiguous project main; pass --project-root <path>"
    );
    Ok(candidates
        .first()
        .and_then(|a| a["cwd"].as_str())
        .map(PathBuf::from))
}

fn canonical(path: &Path) -> Result<PathBuf> {
    let root = std::fs::canonicalize(path).context("project root")?;
    ensure!(root.is_dir(), "project root is not a directory");
    let git = mdv::process::command("git")
        .arg("-C")
        .arg(&root)
        .args(["rev-parse", "--show-toplevel"])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()?;
    if git.status.success() {
        let top = std::fs::canonicalize(PathBuf::from(String::from_utf8(git.stdout)?.trim()))?;
        ensure!(
            !top.join(".git").is_file(),
            "project root must not be a linked worktree"
        );
    }
    Ok(root)
}

pub fn git_root(cwd: &Path) -> Option<PathBuf> {
    let output = mdv::process::command("git")
        .arg("-C")
        .arg(cwd)
        .args(["worktree", "list", "--porcelain", "-z"])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(PathBuf::from(
        String::from_utf8(output.stdout)
            .ok()?
            .split('\0')
            .next()?
            .strip_prefix("worktree ")?,
    ))
}

pub fn resolve(
    roster: &Roster,
    project: &str,
    cwd: &Path,
    explicit: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(root) = explicit {
        let root = canonical(root)?;
        ensure!(
            roster
                .projects
                .get(project)
                .is_none_or(|known| *known == root),
            "project already has a root; use pctl project root to correct it"
        );
        return Ok(root);
    }
    if let Some(root) = roster.projects.get(project) {
        return canonical(root).with_context(|| {
            format!(
                "invalid stored project root; correct it with: pctl project root {project} <path>"
            )
        });
    }
    let main = super::inbox::main(roster, project)
        .as_ref()
        .and_then(|name| roster.entries.get(name))
        .filter(|e| e.closed.is_none())
        .map(|e| e.cwd.clone())
        .or(legacy_main(project)?);
    if let Some(root) = main {
        return canonical(&root)
            .context("registered main cwd is not a project root; pass --project-root <path>");
    }
    if let Some(root) = git_root(cwd)
        && root.file_name().and_then(|n| n.to_str()) == Some(project)
    {
        return canonical(&root);
    }
    anyhow::bail!("unknown project root for {project}; pass --project-root <path> once")
}

pub fn record(
    log: &mut LockedLog,
    roster: &Roster,
    project: &str,
    root: &Path,
    by: Option<&str>,
) -> Result<()> {
    let correction = by.is_some();
    if !correction
        && roster
            .projects
            .get(project)
            .is_some_and(|r| r == root || std::fs::canonicalize(r).ok().as_deref() == Some(root))
    {
        return Ok(());
    }
    ensure!(
        correction || !roster.projects.contains_key(project),
        "project root changed during admission; retry using its corrected root"
    );
    log.append(&Event::Project {
        t: now(),
        project: project.into(),
        root: root.into(),
        correction,
        by: by.map(str::to_owned),
    })
}

/// Identity already established by the app/bridge's actor boundary.
pub(crate) enum RootCaller {
    Person(String),
    Agent(String),
}

pub(crate) fn root_as(
    project: &str,
    path: &Path,
    caller: RootCaller,
    apply_registry: impl FnOnce() -> Result<()>,
) -> Result<Value> {
    root_impl(project, Some(path), false, Some(caller), apply_registry)
}

pub fn root(
    project: &str,
    path: Option<&Path>,
    herdr: bool,
    apply_registry: impl FnOnce() -> Result<()>,
) -> Result<Value> {
    root_impl(project, path, herdr, None, apply_registry)
}

fn root_impl(
    project: &str,
    path: Option<&Path>,
    herdr: bool,
    caller: Option<RootCaller>,
    apply_registry: impl FnOnce() -> Result<()>,
) -> Result<Value> {
    let registry = registry()?;
    let legacy = registry["projects"].as_array().and_then(|ps| {
        ps.iter()
            .find(|p| p["name"] == project || p["id"] == project)
    });
    let project = legacy.and_then(|p| p["name"].as_str()).unwrap_or(project);
    let log = Log::new(super::roster::path()?);
    let known = log.read()?;
    ensure!(
        legacy.is_some()
            || known.projects.contains_key(project)
            || known.entries.values().any(|entry| entry.project == project),
        "unknown project {project}; register it before correcting its root"
    );
    if path.is_none() {
        let roster = log.read()?;
        let root = roster
            .projects
            .get(project)
            .cloned()
            .or_else(|| legacy.and_then(|p| p["root"].as_str()).map(PathBuf::from));
        return Ok(json!({"project":project,"root":root}));
    }
    let sessions = herdr.then(Sessions::from_env).transpose()?;
    let agents = sessions
        .as_ref()
        .map(Sessions::agents)
        .transpose()?
        .unwrap_or_default();
    let mut locked = log.lock()?;
    let roster = locked.read()?;
    let by = actor::root(&roster, sessions.as_ref(), &agents, caller)?;
    actor::authorize(&by, actor::InboxAction::ProjectRoot, project, None, &roster)?;
    let root = std::fs::canonicalize(path.context("root path")?).context("project root")?;
    ensure!(root.is_dir(), "project root is not a directory");
    apply_registry()?;
    record(&mut locked, &roster, project, &root, Some(&by.name))?;
    Ok(json!({"project":project,"root":root,"correction":true}))
}
