use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Read,
    os::{
        fd::AsRawFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    path::Path,
    process::{Child, Command, Output, Stdio},
    sync::Mutex,
};

static HELPERS: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());

struct HelperPid(u32);
impl Drop for HelperPid {
    fn drop(&mut self) {
        HELPERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}
pub(super) struct Helper {
    child: Child,
    registration: HelperPid,
}
impl Helper {
    pub fn spawn(command: &mut Command) -> std::io::Result<Self> {
        let mut helpers = HELPERS.lock().unwrap_or_else(|e| e.into_inner());
        let child = command.spawn()?;
        let pid = child.id();
        helpers.insert(pid);
        Ok(Self {
            child,
            registration: HelperPid(pid),
        })
    }
    pub fn wait_with_output(self) -> std::io::Result<Output> {
        let Self {
            child,
            registration,
        } = self;
        let output = child.wait_with_output();
        drop(registration);
        output
    }
}

/// The grandchild execs a fresh binary before reading files, so it inherits no Rust locks.
pub fn detach(id: &str, attempt: u32, folder: &Path, herdr: bool) -> Result<u32> {
    let (mut reader, writer) = UnixStream::pair()?;
    reader.set_read_timeout(Some(std::time::Duration::from_secs(15)))?;
    let fd = writer.as_raw_fd();
    let mut command = mdv::process::command(std::env::current_exe()?);
    command
        .args(["task", "run", id, &attempt.to_string()])
        .stdin(Stdio::null())
        .env("PCTL_RUNTIME", if herdr { "herdr" } else { "tmux" })
        .stdout(File::create(folder.join("runner.stdout"))?)
        .stderr(File::create(folder.join("runner.stderr"))?);
    if let Some(state) = super::projects::explicit_state_path() {
        command.env("PCTL_STATE", state);
    }
    // SAFETY: only async-signal-safe syscalls execute between fork and exec.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let child = libc::fork();
            if child < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if child > 0 {
                libc::_exit(0);
            }
            let pid = (libc::getpid() as u32).to_ne_bytes();
            if libc::write(fd, pid.as_ptr().cast(), pid.len()) != pid.len() as isize {
                libc::_exit(125);
            }
            Ok(())
        });
    }
    let mut intermediate = command.spawn().context("detach task runner")?;
    drop(writer);
    let mut bytes = [0; 4];
    reader
        .read_exact(&mut bytes)
        .context("detached runner pid handshake")?;
    ensure!(intermediate.wait()?.success(), "runner detach failed");
    Ok(u32::from_ne_bytes(bytes))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Process {
    parent: u32,
    group: u32,
    birth: String,
    cpu: String,
}
struct Census {
    processes: BTreeMap<u32, Process>,
    helpers: BTreeSet<u32>,
}
fn census() -> Result<Census> {
    let child = Helper::spawn(
        mdv::process::command("ps")
            .args(["-S", "-axo", "pid=,ppid=,pgid=,time=,lstart="])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )?;
    // ps includes itself in its output; retain the helper IDs from before they are reaped.
    let helpers = HELPERS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let output = child.wait_with_output()?;
    ensure!(output.status.success(), "process census failed");
    let mut entries = BTreeMap::new();
    for line in String::from_utf8(output.stdout)?.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() < 9 {
            continue;
        }
        entries.insert(
            fields[0].parse()?,
            Process {
                parent: fields[1].parse()?,
                group: fields[2].parse()?,
                birth: fields[4..].join(" "),
                cpu: fields[3].into(),
            },
        );
    }
    Ok(Census {
        processes: entries,
        helpers,
    })
}
pub(super) fn ancestor(root: u32) -> Result<bool> {
    if root <= 1 {
        return Ok(false);
    }
    let processes = census().map_err(|error| error.context(CensusUnavailable))?;
    let mut pid = std::process::id();
    for _ in 0..64 {
        let Some(process) = processes.processes.get(&pid) else {
            return Ok(false);
        };
        pid = process.parent;
        if pid == root {
            return Ok(true);
        }
        if pid <= 1 {
            break;
        }
    }
    Ok(false)
}
#[derive(Debug)]
pub struct CensusUnavailable;
impl std::fmt::Display for CensusUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("process census unavailable")
    }
}
impl std::error::Error for CensusUnavailable {}
pub fn birth(pid: u32) -> Result<Option<String>> {
    Ok(census()?.processes.remove(&pid).map(|p| p.birth))
}
pub fn subreaper() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: this flag changes only orphan adoption by this dedicated runner process.
        ensure!(
            unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } == 0,
            "enable runner child subreaper: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}
#[derive(Default)]
pub struct Tree {
    known: BTreeMap<u32, Process>,
    active: bool,
    live: BTreeSet<u32>,
}
impl Tree {
    pub fn observe(&mut self, root: u32) -> Result<()> {
        self.observe_snapshot(root, census()?);
        Ok(())
    }
    fn observe_snapshot(&mut self, root: u32, snapshot: Census) {
        let Census {
            processes: mut census,
            mut helpers,
        } = snapshot;
        loop {
            let before = helpers.len();
            for (&pid, entry) in &census {
                if helpers.contains(&entry.parent) {
                    helpers.insert(pid);
                }
            }
            if before == helpers.len() {
                break;
            }
        }
        census.retain(|pid, _| !helpers.contains(pid));
        let mut owned = BTreeSet::from([root]);
        owned.extend(
            self.known
                .iter()
                .filter(|(pid, old)| census.get(pid).is_some_and(|p| p.birth == old.birth))
                .map(|(pid, _)| *pid),
        );
        loop {
            let before = owned.len();
            for (&pid, entry) in &census {
                if owned.contains(&entry.parent)
                    || entry.group == root
                    || (cfg!(target_os = "linux") && entry.parent == std::process::id())
                {
                    owned.insert(pid);
                }
            }
            if before == owned.len() {
                break;
            }
        }
        self.active = false;
        self.live.clear();
        for pid in owned {
            if let Some(entry) = census.get(&pid) {
                self.active |= self
                    .known
                    .get(&pid)
                    .is_none_or(|old| old.birth != entry.birth || old.cpu != entry.cpu);
                self.live.insert(pid);
                self.known.insert(pid, entry.clone());
            }
        }
    }
    pub fn active(&self) -> bool {
        self.active
    }
    pub fn waiting_heavy(&self) -> bool {
        let root = std::env::var_os("HEAVY_DIR")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(|h| std::path::PathBuf::from(h).join(".local/state/environment/heavy"))
            });
        root.is_some_and(|root| {
            self.live.iter().any(|pid| {
                std::fs::symlink_metadata(root.join(format!("wait.{pid}")))
                    .is_ok_and(|m| m.is_file())
            })
        })
    }
    pub fn stop(&mut self, root: u32) -> Result<()> {
        self.observe(root)?;
        let current = census()?.processes;
        for (&pid, old) in &self.known {
            if current.get(&pid).is_some_and(|p| p.birth == old.birth) {
                // SAFETY: root is an owned, unreaped child; other PIDs match the observed birth stamp.
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGKILL);
                }
            }
        }
        if current.iter().any(|(pid, entry)| {
            entry.group == root
                && self
                    .known
                    .get(pid)
                    .is_some_and(|old| old.birth == entry.birth)
        }) {
            // SAFETY: a member with the observed birth stamp still owns this process group.
            unsafe {
                libc::kill(-(root as libc::pid_t), libc::SIGKILL);
            }
        }
        Ok(())
    }
}

pub struct ChildTree {
    pub child: std::process::Child,
    pub tree: Tree,
}
impl Drop for ChildTree {
    fn drop(&mut self) {
        let _ = self.tree.stop(self.child.id());
        let _ = self.child.wait();
        #[cfg(target_os = "linux")]
        for &pid in self.tree.known.keys() {
            // SAFETY: waitpid can reap only this runner's children; WNOHANG cannot delay shutdown.
            unsafe {
                libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers_and_their_descendants_neither_enter_ownership_nor_rearm_activity() {
        let runner = std::process::id();
        let root = runner + 10;
        let process = |parent, group| Process {
            parent,
            group,
            birth: "same birth".into(),
            cpu: "00:00:00".into(),
        };
        let snapshot = |helper| Census {
            processes: BTreeMap::from([
                (root, process(runner, root)),
                (root + 1, process(root, root)),
                (root + 2, process(root + 1, root + 2)),
                (root + 3, process(runner, root + 3)),
                (helper, process(runner, helper)),
                (helper + 1, process(helper, helper + 1)),
                (root + 4, process(0, root + 4)),
            ]),
            helpers: BTreeSet::from([helper]),
        };
        let mut tree = Tree::default();
        tree.observe_snapshot(root, snapshot(root + 100));
        assert!(tree.active());
        let mut expected = BTreeSet::from([root, root + 1, root + 2]);
        if cfg!(target_os = "linux") {
            expected.insert(root + 3);
        }
        assert_eq!(tree.live, expected);
        tree.observe_snapshot(root, snapshot(root + 200));
        assert!(
            !tree.active(),
            "a fresh census helper is not harness activity"
        );
        assert_eq!(tree.live, expected);
        assert_eq!(
            tree.known.keys().copied().collect::<BTreeSet<_>>(),
            expected
        );
        let mut busy = snapshot(root + 300);
        busy.processes.get_mut(&(root + 2)).unwrap().cpu = "00:00:01".into();
        tree.observe_snapshot(root, busy);
        assert!(
            tree.active(),
            "real harness descendants still rearm activity"
        );
    }

    #[test]
    fn helper_registration_lasts_until_its_child_is_reaped() {
        use std::io::{BufRead, BufReader};
        let mut helper = Helper::spawn(
            mdv::process::command("/bin/sh")
                .args(["-c", "printf 'ready\n'; read -r line"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
        )
        .unwrap();
        let pid = helper.child.id();
        let mut ready = String::new();
        BufReader::new(helper.child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready, "ready\n");
        assert!(HELPERS.lock().unwrap().contains(&pid));
        drop(helper.child.stdin.take());
        helper.wait_with_output().unwrap();
        assert!(!HELPERS.lock().unwrap().contains(&pid));
    }
}
