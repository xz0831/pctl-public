use super::{
    access,
    roster::{self, Log},
    storage,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

fn git(root: &Path, args: &[&OsStr]) -> Result<std::process::Output> {
    Ok(mdv::process::command("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()?)
}
pub fn target(root: &Path, name: &str) -> Result<PathBuf> {
    ensure!(
        !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
        "worktree name must contain letters, digits, - or _"
    );
    let folder = root
        .file_name()
        .and_then(|s| s.to_str())
        .context("project root has no UTF-8 folder name")?;
    Ok(root
        .parent()
        .context("project root has no parent")?
        .join(format!("{folder}-wt-{name}")))
}
#[derive(serde::Serialize)]
pub struct Plan {
    pub name: String,
    pub base_commit: String,
    pub branch: String,
    pub path: PathBuf,
}
pub fn plan(root: &Path, name: &str) -> Result<Plan> {
    let path = target(root, name)?;
    let head = git(root, &["rev-parse".as_ref(), "HEAD".as_ref()])?;
    ensure!(head.status.success(), "worktree base HEAD missing");
    Ok(Plan {
        name: name.into(),
        base_commit: String::from_utf8(head.stdout)?.trim().into(),
        branch: format!("pctl/task/{name}"),
        path,
    })
}
pub fn create(root: &Path, name: &str) -> Result<Plan> {
    let clean = git(root, &["status".as_ref(), "--porcelain".as_ref()])?;
    ensure!(
        clean.status.success() && clean.stdout.is_empty(),
        "worktree creation requires a clean git base"
    );
    let mut plan = plan(root, name)?;
    ensure!(!plan.path.exists(), "worktree path already exists");
    let added = git(
        root,
        &[
            "worktree".as_ref(),
            "add".as_ref(),
            "--no-track".as_ref(),
            "-b".as_ref(),
            plan.branch.as_ref(),
            plan.path.as_os_str(),
            "HEAD".as_ref(),
        ],
    )?;
    ensure!(
        added.status.success(),
        "git worktree add failed: {}",
        String::from_utf8_lossy(&added.stderr)
    );
    let head = git(&plan.path, &["rev-parse".as_ref(), "HEAD".as_ref()])?;
    ensure!(head.status.success(), "created worktree HEAD missing");
    plan.base_commit = String::from_utf8(head.stdout)?.trim().into();
    Ok(plan)
}
pub fn reclaim(id: &str) -> Result<Value> {
    let _guard = storage::turn_lock(id, false)?.context("task or screen holds its turn lock")?;
    let log = Log::new(roster::path()?).lock()?;
    let roster = log.read()?;
    let record = roster.tasks.get(id).context("unknown task")?;
    ensure!(
        record.verdict().is_some(),
        "open task must be closed before reclaiming its worktree"
    );
    let path = record
        .run()
        .and_then(|r| r.worktree.as_ref())
        .context("task has no managed worktree")?;
    let path = std::fs::canonicalize(path).context("worktree is missing or already reclaimed")?;
    ensure!(
        access::linked_checkout(&path)?,
        "only a linked worktree may be reclaimed"
    );
    let mut holds = vec![];
    for task in roster.tasks.values() {
        if task.verdict().is_none()
            && task
                .run()
                .is_some_and(|r| access::resolved(&r.cwd).is_ok_and(|p| p.starts_with(&path)))
        {
            holds.push(format!("open task {}", task.task.id));
        }
        for report in &task.results {
            for result in &report.paths {
                if access::resolved(result)?.starts_with(&path) {
                    holds.push(format!(
                        "result path {} (task {})",
                        result.display(),
                        task.task.id
                    ));
                }
            }
        }
    }
    let clean = git(&path, &["status".as_ref(), "--porcelain".as_ref()])?;
    ensure!(clean.status.success(), "git status failed");
    if !clean.stdout.is_empty() {
        holds.push(format!(
            "dirty worktree: {}",
            String::from_utf8_lossy(&clean.stdout).trim()
        ));
    }
    let list = git(
        &path,
        &["worktree".as_ref(), "list".as_ref(), "--porcelain".as_ref()],
    )?;
    ensure!(list.status.success(), "git worktree list failed");
    let text = String::from_utf8(list.stdout)?;
    let primary = PathBuf::from(
        text.lines()
            .find_map(|l| l.strip_prefix("worktree "))
            .context("main worktree missing")?,
    );
    let head = git(&path, &["rev-parse".as_ref(), "HEAD".as_ref()])?;
    ensure!(head.status.success(), "worktree HEAD missing");
    let head = String::from_utf8(head.stdout)?;
    let merged = git(
        &primary,
        &[
            "merge-base".as_ref(),
            "--is-ancestor".as_ref(),
            head.trim().as_ref(),
            "HEAD".as_ref(),
        ],
    )?
    .status
    .success();
    let remote = git(
        &path,
        &[
            "for-each-ref".as_ref(),
            "--contains=HEAD".as_ref(),
            "--format=%(refname)".as_ref(),
            "refs/remotes/".as_ref(),
        ],
    )?;
    if !merged && (!remote.status.success() || remote.stdout.is_empty()) {
        holds.push("branch is neither merged into the main checkout nor contained in a remote-tracking ref".into());
    }
    ensure!(holds.is_empty(), "worktree retained:\n{}", holds.join("\n"));
    let trash = PathBuf::from(std::env::var_os("HOME").context("HOME is unset")?).join(".Trash");
    std::fs::create_dir_all(&trash)?;
    let destination = trash.join(format!("pctl-{}-{}", &id[..8], uuid::Uuid::new_v4()));
    let moved = git(
        &primary,
        &[
            "worktree".as_ref(),
            "move".as_ref(),
            path.as_os_str(),
            destination.as_os_str(),
        ],
    )?;
    ensure!(
        moved.status.success(),
        "git worktree move to Trash failed: {}",
        String::from_utf8_lossy(&moved.stderr)
    );
    Ok(json!({"id":id,"worktree":path,"trash":destination,"branch_retained":true}))
}
