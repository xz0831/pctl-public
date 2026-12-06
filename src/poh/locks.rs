use super::{ledger::TaskRecord, roster::Roster, storage};
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::OpenOptionsExt,
};

pub fn validate(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 80
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')),
        "lock name must contain letters, digits, -, _ or ."
    );
    Ok(())
}
pub fn holder<'a>(
    roster: &'a Roster,
    project: &str,
    name: &str,
    except: &str,
) -> Option<&'a TaskRecord> {
    roster
        .tasks
        .values()
        .filter(|r| {
            r.task.id != except
                && r.task.project == project
                && r.task.lock.as_deref() == Some(name)
                && r.turn().is_some_and(|t| t.ended.is_none())
        })
        .min_by_key(|r| r.task.lock_order)
}
pub fn acquire(project: &str, name: &str) -> Result<Option<File>> {
    validate(name)?;
    let folder = storage::root()?.parent().context("POH root")?.join("locks");
    storage::private_dir(&folder)?;
    let hash = format!("{:x}", Sha256::digest(format!("{project}\0{name}")));
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(folder.join(format!("{hash}.lock")))?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(file)),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(e.into()),
    }
}
