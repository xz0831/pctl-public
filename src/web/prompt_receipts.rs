//! A browser retry names the same input, including after the listener or browser restarts.
//! Pending is durable before input starts. An interrupted attempt is never replayed.
use crate::Core;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub(crate) const CAPABILITY: &str = "prompt_receipts_v1";
const LIFETIME: u64 = 86400;
const MAX_RECEIPTS: usize = 4096;

pub(super) fn key(value: &Value) -> Result<Value> {
    let run = value["run"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("run required for send receipt")?;
    let nonce = crate::id().replace('-', "");
    Ok(json!({"request_id":format!("{:08x}{}",crate::now(),&nonce[..24]),"run":run}))
}
fn issued_at(id: &str) -> Result<u64> {
    ensure!(
        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid request_id"
    );
    Ok(u64::from_str_radix(&id[..8], 16)?)
}
fn current_key(id: &str) -> Result<()> {
    let issued = issued_at(id)?;
    let now = crate::now();
    // Removing an expired record must never make its old identity a fresh send.
    ensure!(
        issued <= now && now - issued <= LIFETIME,
        "send_record_expired: saved send record expired; no new input started; check the session, then clear the draft to start a new message"
    );
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    run: String,
    fingerprint: String,
    outcome: Option<Outcome>,
}
#[derive(Serialize, Deserialize)]
enum Outcome {
    Returned(Value),
    Failed(String),
}

fn request(value: &Value) -> Result<(&str, &str)> {
    let id = value["request_id"]
        .as_str()
        .context("request_id required")?;
    ensure!(
        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid request_id"
    );
    let run = value["run"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("run required for send receipt")?;
    Ok((id, run))
}
fn directory(core: &Core, name: &str) -> Result<PathBuf> {
    let registry = core.registry()?;
    let agent = core.by_name(&registry, name)?;
    Ok(core.state.join("prompt-receipts").join(&agent.id))
}
fn load(path: &Path) -> Result<Option<Receipt>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(e)
                .context("outcome_unknown: cannot read original send receipt; no input replayed");
        }
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.permissions().mode() & 0o077 == 0,
        "outcome_unknown: invalid original send receipt; no input replayed"
    );
    serde_json::from_reader(file)
        .map(Some)
        .context("outcome_unknown: original send receipt is unreadable; no input replayed")
}
fn save(path: &Path, receipt: &Receipt) -> Result<()> {
    crate::atomic::write(
        path,
        &serde_json::to_vec(receipt)?,
        0o600,
        crate::atomic::Flush::FileAndFolder,
    )?;
    Ok(())
}
fn reply(receipt: Receipt, id: &str, run: &str) -> Result<Value> {
    ensure!(
        receipt.run == run,
        "idempotency_conflict: request_id belongs to another run"
    );
    match receipt.outcome {
        Some(Outcome::Returned(mut value)) => {
            value["request_id"] = json!(id);
            value["deduplicated"] = json!(true);
            Ok(value)
        }
        Some(Outcome::Failed(error)) => bail!(
            "outcome_unknown: original input attempt failed without a confirmed result; no input replayed: {error}"
        ),
        None => bail!("outcome_unknown: original send has no confirmed outcome; no input replayed"),
    }
}

pub(super) fn status(core: &Core, name: &str, value: &Value) -> Result<Value> {
    let (id, run) = request(value)?;
    status_at(&directory(core, name)?.join(format!("{id}.json")), id, run)
}
fn status_at(path: &Path, id: &str, run: &str) -> Result<Value> {
    current_key(id)?;
    let Some(receipt) = load(path)? else {
        return Ok(json!({"state":"not_found", "request_id":id, "run":run}));
    };
    ensure!(
        receipt.run == run,
        "idempotency_conflict: request_id belongs to another run"
    );
    Ok(match receipt.outcome {
        Some(Outcome::Returned(value)) => {
            json!({"state":"complete", "request_id":id, "run":run, "response":value})
        }
        Some(Outcome::Failed(_)) => json!({"state":"unknown", "request_id":id, "run":run}),
        None => json!({"state":"unknown", "request_id":id, "run":run}),
    })
}

pub(super) fn send(
    core: &Core,
    name: &str,
    value: &Value,
    input: impl FnOnce() -> Result<Value>,
) -> Result<Value> {
    // Older clients retain their prompt contract. New clients check receipt support before input.
    if value.get("request_id").is_none() {
        return input();
    }
    let (id, run) = request(value)?;
    let fingerprint = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&json!([
            run,
            value["text"],
            value.get("uploads").cloned().unwrap_or(json!([]))
        ]))?)
    );
    send_at(&directory(core, name)?, id, run, &fingerprint, input)
}
fn private_lock(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.permissions().mode() & 0o077 == 0,
        "invalid send receipt lock"
    );
    Ok(file)
}
fn prune(dir: &Path) -> Result<BTreeSet<String>> {
    let mut keys = BTreeSet::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        let name = name.to_str().context("invalid send receipt filename")?;
        if name == ".store.lock" {
            continue;
        }
        if let Some(id) = name
            .strip_suffix(".json")
            .or_else(|| name.strip_suffix(".lock"))
        {
            issued_at(id)?;
            keys.insert(id.to_owned());
        }
    }
    let now = crate::now();
    let mut changed = false;
    for id in keys.clone() {
        let issued = issued_at(&id)?;
        if issued > now || now - issued <= LIFETIME {
            continue;
        }
        let lock_path = dir.join(format!("{id}.lock"));
        let lock = private_lock(&lock_path)?;
        match fs2::FileExt::try_lock_exclusive(&lock) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => return Err(e.into()),
        }
        match fs::remove_file(dir.join(format!("{id}.json"))) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        fs::remove_file(lock_path)?;
        keys.remove(&id);
        changed = true;
    }
    crate::atomic::sweep(dir, 0);
    if changed {
        File::open(dir)?.sync_all()?;
    }
    Ok(keys)
}
fn send_at(
    dir: &Path,
    id: &str,
    run: &str,
    fingerprint: &str,
    input: impl FnOnce() -> Result<Value>,
) -> Result<Value> {
    current_key(id)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    for folder in [dir.parent().context("send receipt folder")?, dir] {
        let meta = fs::symlink_metadata(folder)?;
        ensure!(
            meta.is_dir() && meta.permissions().mode() & 0o077 == 0,
            "invalid send receipt folder"
        );
    }
    let admission = private_lock(&dir.join(".store.lock"))?;
    ensure!(
        crate::lock_within(&admission, std::time::Duration::from_secs(5))?,
        "send receipt store is busy; no new input started"
    );
    let keys = prune(dir)?;
    current_key(id)?;
    ensure!(
        keys.contains(id) || keys.len() < MAX_RECEIPTS,
        "send_receipt_limit: recipient has too many recent send records; no new input started; keep the draft and try later"
    );
    let path = dir.join(format!("{id}.json"));
    let lock = private_lock(&dir.join(format!("{id}.lock")))?;
    match fs2::FileExt::try_lock_exclusive(&lock) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            // A child forked elsewhere in this process holds the lock until it execs; a saved
            // outcome is final whoever still holds it.
            match load(&path)? {
                Some(receipt) if receipt.outcome.is_some() => {
                    ensure!(
                        receipt.fingerprint == fingerprint,
                        "idempotency_conflict: request_id already binds different input"
                    );
                    return reply(receipt, id, run);
                }
                _ => {
                    bail!("outcome_unknown: original send is still in progress; no input replayed")
                }
            }
        }
        Err(e) => return Err(e.into()),
    }
    if let Some(receipt) = load(&path)? {
        ensure!(
            receipt.fingerprint == fingerprint,
            "idempotency_conflict: request_id already binds different input"
        );
        return reply(receipt, id, run);
    }
    let mut receipt = Receipt {
        run: run.into(),
        fingerprint: fingerprint.into(),
        outcome: None,
    };
    save(&path, &receipt).context("send was not started because its receipt could not be saved")?;
    // This parent entry is new on the first send; keep its name through a power loss too.
    File::open(dir.parent().context("send receipt folder")?)?.sync_all()?;
    File::open(
        dir.parent()
            .and_then(Path::parent)
            .context("send receipt state")?,
    )?
    .sync_all()?;
    drop(admission);
    let result = input();
    receipt.outcome = Some(match &result {
        Ok(value) => Outcome::Returned(value.clone()),
        Err(error) => Outcome::Failed(format!("{error:#}")),
    });
    save(&path, &receipt).context(
        "outcome_unknown: input attempted but its outcome could not be saved; no input replayed",
    )?;
    result
        .context(
            "outcome_unknown: input attempt did not return a confirmed result; no input replayed",
        )
        .map(|mut value| {
            value["request_id"] = json!(id);
            value["deduplicated"] = json!(false);
            value
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };
    fn id(nonce: u64) -> String {
        static TIME: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let now = TIME.get_or_init(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        });
        format!("{now:08x}{nonce:024x}")
    }
    fn dir(root: &Path) -> PathBuf {
        root.join("receipts").join("agent")
    }

    #[test]
    fn original_outcome_survives_reopening_and_conflicts_never_send() {
        let id = id(1);
        let root = tempfile::tempdir().unwrap();
        let path = dir(root.path());
        let calls = AtomicUsize::new(0);
        let input = || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"result":"delivered; acceptance unverified"}))
        };
        assert_eq!(
            send_at(&path, &id, "run-a", "payload-a", input).unwrap()["deduplicated"],
            false
        );
        assert_eq!(
            send_at(&path, &id, "run-a", "payload-a", input).unwrap()["deduplicated"],
            true
        );
        assert!(
            send_at(&path, &id, "run-a", "payload-b", input)
                .unwrap_err()
                .to_string()
                .contains("idempotency_conflict")
        );
        assert!(
            send_at(&path, &id, "run-b", "payload-a", input)
                .unwrap_err()
                .to_string()
                .contains("idempotency_conflict")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            status_at(&path.join(format!("{id}.json")), &id, "run-a").unwrap()["state"],
            "complete"
        );
    }
    #[test]
    fn interrupted_and_damaged_receipts_never_replay_input() {
        let id = id(1);
        let root = tempfile::tempdir().unwrap();
        let path = dir(root.path());
        let crash = std::panic::catch_unwind(|| {
            let _ = send_at(&path, &id, "run-a", "payload-a", || -> Result<Value> {
                panic!("after input, before recording outcome")
            });
        });
        assert!(crash.is_err());
        assert!(
            send_at(&path, &id, "run-a", "payload-a", || panic!("replayed"))
                .unwrap_err()
                .to_string()
                .contains("outcome_unknown")
        );
        let file = path.join(format!("{id}.json"));
        fs::write(&file, b"partial").unwrap();
        assert!(
            send_at(&path, &id, "run-a", "payload-a", || panic!("replayed"))
                .unwrap_err()
                .to_string()
                .contains("outcome_unknown")
        );
    }
    #[test]
    fn an_error_after_input_remains_unknown_and_never_replays() {
        let id = id(1);
        let root = tempfile::tempdir().unwrap();
        let path = dir(root.path());
        let calls = AtomicUsize::new(0);
        let first = send_at(&path, &id, "run-a", "payload-a", || {
            calls.fetch_add(1, Ordering::SeqCst);
            bail!("late storage error")
        });
        assert!(first.unwrap_err().to_string().contains("outcome_unknown"));
        assert!(
            send_at(&path, &id, "run-a", "payload-a", || panic!(
                "replayed after error"
            ))
            .unwrap_err()
            .to_string()
            .contains("outcome_unknown")
        );
        assert_eq!(
            status_at(&path.join(format!("{id}.json")), &id, "run-a").unwrap()["state"],
            "unknown"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn concurrent_retry_observes_pending_and_writes_input_once() {
        let id = id(1);
        let root = tempfile::tempdir().unwrap();
        let path = dir(root.path());
        let worker_path = path.clone();
        let worker_id = id.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let worker_calls = calls.clone();
        let (started, ready) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            send_at(&worker_path, &worker_id, "run-a", "payload-a", || {
                worker_calls.fetch_add(1, Ordering::SeqCst);
                started.send(()).unwrap();
                wait.recv().unwrap();
                Ok(json!({"result":"delivered; acceptance unverified"}))
            })
        });
        ready.recv().unwrap();
        assert_eq!(
            status_at(&path.join(format!("{id}.json")), &id, "run-a").unwrap()["state"],
            "unknown"
        );
        assert!(
            send_at(&path, &id, "run-a", "payload-a", || panic!(
                "duplicate concurrent input"
            ))
            .is_err()
        );
        release.send(()).unwrap();
        worker.join().unwrap().unwrap();
        assert_eq!(
            send_at(&path, &id, "run-a", "payload-a", || panic!(
                "duplicate completed input"
            ))
            .unwrap()["deduplicated"],
            true
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn retry_after_completion_is_deduplicated_while_a_forked_child_holds_the_lock() {
        use std::os::unix::process::CommandExt;
        let id = id(2);
        let root = tempfile::tempdir().unwrap();
        let path = dir(root.path());
        let (worker_path, worker_id) = (path.clone(), id.clone());
        let (started, ready) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            send_at(&worker_path, &worker_id, "run-a", "payload-a", || {
                started.send(()).unwrap();
                wait.recv().unwrap();
                Ok(json!({"result":"delivered; acceptance unverified"}))
            })
        });
        ready.recv().unwrap();
        // Another thread spawns while the send holds its lock: the child keeps a copy of the
        // locked descriptor from fork until exec.
        let mut forked = [0; 2];
        // SAFETY: pipe writes two descriptors into the two-element array.
        assert_eq!(unsafe { libc::pipe(forked.as_mut_ptr()) }, 0);
        let signal = forked[1];
        let spawner = std::thread::spawn(move || {
            let mut command = crate::child_command("true");
            // SAFETY: write and usleep are async-signal-safe and touch no parent state.
            unsafe {
                command.pre_exec(move || {
                    libc::write(signal, [1u8].as_ptr().cast(), 1);
                    libc::usleep(1_500_000);
                    Ok(())
                });
            }
            command.spawn().unwrap().wait().unwrap()
        });
        let mut byte = 0u8;
        // SAFETY: reads one byte into a live local.
        assert_eq!(
            unsafe { libc::read(forked[0], (&raw mut byte).cast(), 1) },
            1
        );
        release.send(()).unwrap();
        worker.join().unwrap().unwrap();
        let retry = send_at(&path, &id, "run-a", "payload-a", || {
            panic!("duplicate completed input")
        });
        spawner.join().unwrap();
        // SAFETY: both descriptors came from pipe above and are closed once.
        unsafe {
            libc::close(forked[0]);
            libc::close(forked[1]);
        }
        assert_eq!(retry.unwrap()["deduplicated"], true);
    }
    #[test]
    fn old_keys_are_pruned_and_remain_non_replayable() {
        let root = tempfile::tempdir().unwrap();
        let path = dir(root.path());
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)
            .unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let old = format!("{:08x}{:024x}", now - 86401, 1);
        let receipt = Receipt {
            run: "run-a".into(),
            fingerprint: "payload-a".into(),
            outcome: None,
        };
        save(&path.join(format!("{old}.json")), &receipt).unwrap();
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(path.join(format!("{old}.lock")))
            .unwrap();
        send_at(&path, &id(2), "run-a", "payload-a", || {
            Ok(json!({"result":"delivered"}))
        })
        .unwrap();
        assert!(
            !path.join(format!("{old}.json")).exists(),
            "expired receipt must be pruned on write"
        );
        assert!(
            !path.join(format!("{old}.lock")).exists(),
            "expired lock must be pruned too"
        );
        assert!(
            send_at(&path, &old, "run-a", "payload-a", || panic!(
                "expired key replayed"
            ))
            .is_err()
        );
    }
    #[test]
    fn a_full_store_refuses_new_keys_without_losing_existing_outcomes() {
        let root = tempfile::tempdir().unwrap();
        let path = dir(root.path());
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)
            .unwrap();
        let receipt = Receipt {
            run: "run-a".into(),
            fingerprint: "payload-a".into(),
            outcome: Some(Outcome::Returned(json!({"result":"delivered"}))),
        };
        let bytes = serde_json::to_vec(&receipt).unwrap();
        for n in 0..4096 {
            let file = path.join(format!("{}.json", id(n)));
            fs::write(&file, &bytes).unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let calls = AtomicUsize::new(0);
        let next = send_at(&path, &id(4096), "run-a", "payload-a", || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"result":"delivered"}))
        });
        assert!(next.is_err(), "the recipient cap must refuse a new key");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "capacity refusal starts no input"
        );
        assert_eq!(
            send_at(&path, &id(0), "run-a", "payload-a", || panic!(
                "existing replayed"
            ))
            .unwrap()["deduplicated"],
            true
        );
    }
    #[test]
    fn expiry_while_waiting_for_admission_never_replays() {
        let root = tempfile::tempdir().unwrap();
        let dir = dir(root.path());
        let issued = crate::now() - LIFETIME + 1;
        let id = format!("{issued:08x}{:024x}", 77);
        let calls = Arc::new(AtomicUsize::new(0));
        send_at(&dir, &id, "run-a", "same-payload", || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"result":"delivered; acceptance unverified"}))
        })
        .unwrap();

        let admission = private_lock(&dir.join(".store.lock")).unwrap();
        fs2::FileExt::lock_exclusive(&admission).unwrap();
        let worker_dir = dir.clone();
        let worker_id = id.clone();
        let worker_calls = calls.clone();
        let (started, ready) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            started.send(()).unwrap();
            send_at(&worker_dir, &worker_id, "run-a", "same-payload", || {
                worker_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({"result":"delivered; acceptance unverified"}))
            })
        });
        ready.recv().unwrap();
        while crate::now() <= issued + LIFETIME {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        drop(admission);
        let result = worker.join().unwrap();
        println!(
            "same_key={id} issued={issued} now={} callback_count={} result={result:?}",
            crate::now(),
            calls.load(Ordering::SeqCst)
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a waiter crossing expiry replayed the completed input"
        );
    }
}
