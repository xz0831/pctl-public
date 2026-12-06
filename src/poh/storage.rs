use super::{
    ledger::TaskRecord,
    roster::{self, Event, Log},
};
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub fn root() -> Result<PathBuf> {
    Ok(roster::path()?
        .parent()
        .context("POH directory")?
        .join("runs"))
}
pub fn directory(id: &str, attempt: u32, n: u32) -> Result<PathBuf> {
    ensure!(uuid::Uuid::parse_str(id).is_ok(), "invalid task id");
    ensure!(attempt > 0 && n > 0, "invalid attempt or turn");
    Ok(root()?
        .join(id)
        .join(attempt.to_string())
        .join(n.to_string()))
}
pub fn private_dir(path: &Path) -> Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    Ok(())
}
pub fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}
/// Replace a runner-owned cache file inside a folder the worker may write to. The temp file is
/// created exclusively (never through a planted link) and renamed over the name, so a link the
/// worker left at `path` is replaced, not followed.
pub fn replace(path: &Path, bytes: &[u8]) -> Result<()> {
    let temporary = path.with_file_name(format!(".cache-{}.tmp", uuid::Uuid::new_v4()));
    write_new(&temporary, bytes)?;
    std::fs::rename(&temporary, path)?;
    Ok(())
}
/// Read a small runner cache file only when it is a regular file: a link planted by the worker is
/// not followed.
pub fn read_cache(path: &Path) -> Option<String> {
    use std::io::Read;
    // One open that refuses a link, then every check on that handle: no second lookup by path.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > 64 * 1024 {
        return None;
    }
    let mut text = String::new();
    file.take(64 * 1024).read_to_string(&mut text).ok()?;
    Some(text)
}
pub fn turn_lock(id: &str, blocking: bool) -> Result<Option<File>> {
    ensure!(uuid::Uuid::parse_str(id).is_ok(), "invalid task id");
    let folder = root()?.join(id);
    private_dir(&folder)?;
    let lock = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(folder.join("turn.lock"))?;
    if blocking {
        lock.lock_exclusive()?;
    } else {
        match lock.try_lock_exclusive() {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Some(lock))
}
pub fn record(id: &str) -> Result<TaskRecord> {
    Log::new(roster::path()?)
        .read()?
        .tasks
        .remove(id)
        .context("unknown task")
}
pub fn resolve(id: &str) -> Result<String> {
    let roster = Log::new(roster::path()?).read()?;
    let matches: Vec<_> = roster
        .tasks
        .keys()
        .filter(|key| key.starts_with(id))
        .collect();
    ensure!(
        id.len() >= 8,
        "task prefix must contain at least 8 characters"
    );
    ensure!(matches.len() <= 1, "ambiguous task prefix; use the full id");
    matches
        .first()
        .map(|id| (*id).clone())
        .context("unknown task")
}
pub fn append(events: &[Event]) -> Result<()> {
    let mut log = Log::new(roster::path()?).lock()?;
    log.append_many(events)?;
    Ok(())
}
pub fn busy(record: &TaskRecord) -> Result<bool> {
    let Some(turn) = record.turn().filter(|t| t.ended.is_none()) else {
        return Ok(false);
    };
    let Some(run) = record.run() else {
        return Ok(false);
    };
    if run.runner_pid == 0 {
        return Ok(false);
    }
    // A completed runner can still be reaping; the turn's durable terminal row wins.
    let alive = unsafe { libc::kill(run.runner_pid as libc::pid_t, 0) } == 0;
    if !alive {
        return Ok(false);
    }
    let folder = directory(&record.task.id, turn.attempt, turn.n)?;
    let stamp = std::fs::read_to_string(folder.join("runner.identity"))?;
    Ok(super::process::birth(run.runner_pid)?.as_deref() == Some(stamp.trim()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn replace_and_read_cache_never_follow_a_planted_link() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        let name = dir.path().join("progress");
        std::os::unix::fs::symlink(&victim, &name).unwrap();
        assert_eq!(super::read_cache(&name), None, "a link is not read");
        super::replace(&name, b"new").unwrap();
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"keep",
            "the link target is untouched"
        );
        assert!(std::fs::symlink_metadata(&name).unwrap().is_file());
        assert_eq!(super::read_cache(&name).as_deref(), Some("new"));
    }
}
