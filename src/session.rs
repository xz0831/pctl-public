//! Name-addressed session commands:
//! list/get/prompt/wait/read/whoami, harness conversation IDs kept across restarts,
//! and restore after the tmux server is gone (reboot).
use crate::policy::Seen;
use crate::{Agent, Core, Registry, Run, ensure_terminal_input, now, update};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    fs,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant, UNIX_EPOCH},
};
use uuid::Uuid;

/// Expected browser target, checked at every name resolution and final pane guard.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedSession {
    agent_id: String,
    harness: String,
    conversation: Option<String>,
    run: Option<String>,
}
thread_local! {
    static EXPECTED_SESSION: std::cell::RefCell<Option<(PathBuf, String, ExpectedSession)>> = const { std::cell::RefCell::new(None) };
}
pub(crate) struct Expecting(Option<(PathBuf, String, ExpectedSession)>);
impl Expecting {
    pub(crate) fn enter(core: &Core, name: &str, value: Option<&Value>) -> Result<Self> {
        let expected = value
            .map(|v| -> Result<_> {
                ensure!(
                    v.get("conversation").is_some(),
                    "expected conversation required"
                );
                let target: ExpectedSession =
                    serde_json::from_value(v.clone()).context("invalid expected session")?;
                ensure!(
                    !target.agent_id.is_empty() && !name.is_empty(),
                    "expected agent and name required"
                );
                Ok((core.state.clone(), name.to_string(), target))
            })
            .transpose()?;
        Ok(Self(
            EXPECTED_SESSION.with_borrow_mut(|e| std::mem::replace(e, expected)),
        ))
    }
}
impl Drop for Expecting {
    fn drop(&mut self) {
        EXPECTED_SESSION.with_borrow_mut(|e| *e = self.0.take());
    }
}
pub(crate) fn expected_session(state: &Path, name: &str) -> Option<Value> {
    EXPECTED_SESSION.with_borrow(|expected| {
        expected
            .as_ref()
            .filter(|(s, n, _)| s == state && n == name)
            .and_then(|(_, _, target)| serde_json::to_value(target).ok())
    })
}
/// Only the locked lifecycle mutation advances this request to its resulting identity.
pub(crate) fn lifecycle_expected(core: &Core, registry: &Registry, agent: &str) -> Result<()> {
    EXPECTED_SESSION.with_borrow_mut(|expected| {
        if let Some((state, name, target)) = expected
            && state == &core.state
            && target.agent_id == agent
        {
            let profile = registry
                .agents
                .iter()
                .find(|a| a.id == agent)
                .context("session missing after lifecycle action")?;
            ensure!(
                profile.name == *name && harness(&profile.argv) == target.harness,
                "stale_session: lifecycle target changed"
            );
            target.conversation = profile.conversation.clone();
            target.run = registry
                .runs
                .iter()
                .find(|r| r.agent_id == agent)
                .map(|r| r.id.clone());
        }
        Ok(())
    })
}
pub(crate) fn check_expected(core: &Core, registry: &Registry, agent: &Agent) -> Result<()> {
    EXPECTED_SESSION.with_borrow(|expected| {
        if let Some((state, name, target)) = expected && state == &core.state && (agent.name == *name || agent.id == target.agent_id) {
            ensure!(agent.id == target.agent_id && agent.name == *name
                && harness(&agent.argv) == target.harness && agent.conversation == target.conversation
                && target.run.as_ref().is_none_or(|run| registry.runs.iter().any(|r| r.agent_id == agent.id && r.id == *run)),
                "stale_session: this session changed; refresh to select it again. Your draft is preserved");
        }
        Ok(())
    })
}

/// Past this size `closed.jsonl` keeps its newest half; the older records move to
/// `closed/<YYYY-MM>.jsonl` (nothing is dropped: the outcomes feed a weekly table).
const CLOSED_LOG_CAP: u64 = 256 * 1024;

/// `YYYY-MM` (UTC) of a Unix time, by the days-to-civil rule.
pub(crate) fn year_month(secs: u64) -> String {
    let z = (secs / 86400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}")
}

/// Add a record to `closed.jsonl` (0600). Past `cap` bytes the newest half stays and the older
/// records are appended to `closed/<YYYY-MM>.jsonl` by their `closed_at` month (`unknown` for a
/// line without one), before the recent file is rewritten: a crash in between repeats records,
/// it never loses one. The caller holds the registry lock.
fn append_closed(state: &Path, line: &str, cap: u64) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let path = state.join("closed.jsonl");
    if path.symlink_metadata().is_ok() {
        crate::private_path(&path, false)?;
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)?;
    crate::private_path(&path, false)?;
    f.write_all(format!("{line}\n").as_bytes())?;
    if f.metadata()?.len() <= cap {
        return Ok(());
    }
    let bytes = fs::read(&path)?;
    let from = bytes.len() - (cap / 2) as usize;
    // Start the kept part at a line: a cut can fall in the middle of one.
    let at = bytes[from..]
        .iter()
        .position(|b| *b == b'\n')
        .map_or(bytes.len(), |i| from + i + 1);
    let mut months: std::collections::BTreeMap<String, Vec<u8>> = Default::default();
    for l in bytes[..at].split_inclusive(|b| *b == b'\n') {
        let month = serde_json::from_slice::<Value>(l)
            .ok()
            .and_then(|v| v["closed_at"].as_u64())
            .map_or_else(|| "unknown".to_string(), year_month);
        months.entry(month).or_default().extend_from_slice(l);
    }
    let dir = state.join("closed");
    if dir.symlink_metadata().is_err() {
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
    }
    crate::private_path(&dir, true)?;
    for (month, lines) in months {
        let file = dir.join(format!("{month}.jsonl"));
        if file.symlink_metadata().is_ok() {
            crate::private_path(&file, false)?;
        }
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&file)?
            .write_all(&lines)?;
    }
    crate::atomic::write(&path, &bytes[at..], 0o600, crate::atomic::Flush::No)?;
    Ok(())
}

/// `session add --task <file> [--read <doc>]…`: the one first prompt a new session gets.
#[derive(Clone, Debug, PartialEq)]
pub struct StartPacket {
    pub task: Option<String>,
    pub read: Vec<String>,
    pub memory_note: Option<String>,
    /// The project's notes file: a task's first prompt says where notes go, recall first, note
    /// results (`session add` sets it).
    pub notes: Option<String>,
}
impl StartPacket {
    /// Paths relative to `base` (the add's `--cwd`), made absolute; each must exist.
    pub fn resolve(base: &Path, task: &Path, read: &[PathBuf]) -> Result<StartPacket> {
        Self::resolve_optional(base, Some(task), read)
    }
    fn resolve_optional(base: &Path, task: Option<&Path>, read: &[PathBuf]) -> Result<StartPacket> {
        let task = task
            .map(|task| {
                let task = packet_path(base, task, "--task")?;
                ensure!(Path::new(&task).is_file(), "--task {task} is not a file");
                Ok(task)
            })
            .transpose()?;
        let read = read
            .iter()
            .map(|d| packet_path(base, d, "--read"))
            .collect::<Result<_>>()?;
        Ok(StartPacket {
            task,
            read,
            memory_note: None,
            notes: None,
        })
    }
    pub fn prompt(&self) -> String {
        let mut parts = Vec::new();
        if let Some(task) = &self.task {
            parts.push(format!("Task: {task}."));
        }
        if !self.read.is_empty() {
            parts.push(format!("Read first: {}.", self.read.join(", ")));
        }
        if let Some(note) = &self.memory_note {
            parts.push(note.clone());
        }
        if let (Some(_), Some(notes)) = (&self.task, &self.notes) {
            parts.push(format!("Project notes: {notes}. Recall first: pctl recall <words>. Note results and decisions: pctl note \"<line>\" --kind result."));
        }
        if self.task.is_some() {
            parts.push("Then do the task.".into());
        }
        parts.join(" ")
    }
}
fn packet_path(base: &Path, path: &Path, flag: &str) -> Result<String> {
    let full = fs::canonicalize(base.join(path))
        .with_context(|| format!("{flag} {} does not exist", path.display()))?;
    let text = full
        .to_str()
        .with_context(|| format!("{flag} {} is not UTF-8", full.display()))?;
    // The prompt is one line.
    ensure!(
        !text.chars().any(char::is_control),
        "{flag} {text:?} contains a control character"
    );
    Ok(text.to_string())
}

// A prompt is an active request: macOS otherwise coalesces each sleep by up to ~150 ms.
fn prompt_pause(ms: u32) {
    #[cfg(target_os = "macos")]
    if prompt_timer(ms).is_ok() {
        return;
    }
    std::thread::sleep(Duration::from_millis(u64::from(ms)));
}
#[cfg(target_os = "macos")]
fn prompt_timer(ms: u32) -> std::io::Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let data = isize::try_from(u64::from(ms) * 1000).map_err(std::io::Error::other)?;
    // SAFETY: kqueue returns a new owned descriptor; kevent borrows valid stack storage.
    unsafe {
        let fd = libc::kqueue();
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let queue = OwnedFd::from_raw_fd(fd);
        let event = libc::kevent {
            ident: 1,
            filter: libc::EVFILT_TIMER,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_USECONDS | libc::NOTE_CRITICAL,
            data,
            udata: std::ptr::null_mut(),
        };
        if libc::kevent(
            queue.as_raw_fd(),
            &event,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        ) < 0
        {
            return Err(std::io::Error::last_os_error());
        }
        loop {
            let mut ready = std::mem::MaybeUninit::<libc::kevent>::uninit();
            let n = libc::kevent(
                queue.as_raw_fd(),
                std::ptr::null(),
                0,
                ready.as_mut_ptr(),
                1,
                std::ptr::null(),
            );
            if n == 1 {
                let ready = ready.assume_init();
                if ready.flags & libc::EV_ERROR == 0
                    && ready.filter == libc::EVFILT_TIMER
                    && ready.ident == 1
                {
                    return Ok(());
                }
                return Err(std::io::Error::other("prompt timer failed"));
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

/// `[context] state_budget_kb` from config.toml.
fn state_budget(text: &str) -> Option<u64> {
    crate::app::keys::section(text, "context")
        .into_iter()
        .rev()
        .find(|(k, _)| k == "state_budget_kb")
        .and_then(|(_, v)| v.parse().ok())
}
/// The project's progress file: `AGENTS.docs/STATE.md`, else `STATE.md`, and its size in KB
/// (rounded up). Only read, never edited.
fn progress(root: &Path) -> Option<(PathBuf, u64)> {
    ["AGENTS.docs/STATE.md", "STATE.md"].iter().find_map(|f| {
        let path = root.join(f);
        let meta = fs::metadata(&path).ok().filter(|m| m.is_file())?;
        Some((path, meta.len().div_ceil(1024)))
    })
}
/// Close's size line: `progress_file`, `progress_kb` and, over the budget, `tidy`.
fn progress_fields(root: &Path, budget: Option<u64>) -> Value {
    let Some((path, kb)) = progress(root) else {
        return json!({"progress_file": null, "progress_kb": null});
    };
    let mut v = json!({"progress_file": path, "progress_kb": kb});
    if budget.is_some_and(|b| kb > b) {
        v["tidy"] = json!(format!(
            "{} is {kb} KB; move finished rows to its history",
            path.display()
        ));
    }
    v
}

/// The harnesses PCTL knows, by executable name.
pub const HARNESSES: [&str; 6] = ["claude", "codex", "opencode", "hermes", "qwen", "kimi"];
/// The harness a profile runs, including the known agent-on launch contract.
pub fn harness(argv: &[String]) -> &'static str {
    command(argv).map_or("", |launch| launch.harness)
}
pub(crate) struct Launch<'a> {
    pub harness: &'static str,
    pub args: usize,
    task: Option<&'a str>,
    native: bool,
}
fn executable_at(argv: &[String]) -> Option<usize> {
    argv.iter().position(|a| a != "env" && !env_assignment(a))
}
/// The selected harness and the start of its passthrough arguments, after any launcher route.
fn command(argv: &[String]) -> Option<Launch<'_>> {
    let at = executable_at(argv)?;
    let name = Path::new(&argv[at]).file_name()?.to_str()?;
    if let Some(h) = HARNESSES.into_iter().find(|h| *h == name) {
        return Some(Launch {
            harness: h,
            args: at + 1,
            task: None,
            native: false,
        });
    }
    agent_on_command(name, &argv[at + 1..]).map(|mut launch| {
        launch.args += at + 1;
        launch
    })
}

/// Only these shims choose a harness; a route or model name never does.
pub(crate) fn agent_on_command<'a>(name: &str, args: &'a [String]) -> Option<Launch<'a>> {
    let (mut h, mut at) = match name {
        "claude-on" => ("claude", 0),
        "codex-on" => ("codex", 0),
        "agent-on" => {
            let at = usize::from(args.first().is_some_and(|a| a == "--json"));
            (args.get(at)? == "launch").then_some(("claude", at + 1))?
        }
        _ => return None,
    };
    let mut task = None;
    let mut native = false;
    while let Some(arg) = args.get(at) {
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(f, v)| (f, Some(v)));
        match flag {
            "--harness" | "--sonnet" | "--haiku" | "--task" | "--handoff" | "--session-store" => {
                let value = if let Some(value) = inline {
                    value
                } else {
                    at += 1;
                    args.get(at)?.as_str()
                };
                if flag == "--harness" {
                    h = match value {
                        "claude" => "claude",
                        "codex" => "codex",
                        _ => return None,
                    };
                } else if flag == "--task" {
                    task = Some(value);
                } else if flag == "--session-store" {
                    native = value == "native";
                }
            }
            "--json" | "--discover" | "--lean" if inline.is_none() => {}
            "--" => {
                return args.get(at + 1).map(|_| Launch {
                    harness: h,
                    args: at + 2,
                    task,
                    native,
                });
            }
            _ if arg.starts_with('-') => return None,
            _ => {
                return Some(Launch {
                    harness: h,
                    args: at + 1,
                    task,
                    native,
                });
            }
        }
        at += 1;
    }
    None
}

pub(crate) fn is_agent_on(argv: &[String]) -> bool {
    argv.iter()
        .find(|a| *a != "env" && !env_assignment(a))
        .and_then(|a| Path::new(a).file_name())
        .and_then(|n| n.to_str())
        .is_some_and(|n| matches!(n, "agent-on" | "claude-on" | "codex-on"))
        && command(argv).is_some()
}

/// A wrapper's own flags, route and a prompt after `--` cannot select the harness's settings.
pub(crate) fn harness_args(argv: &[String]) -> &[String] {
    let args = command(argv).map_or(argv, |launch| &argv[launch.args..]);
    &args[..args.iter().position(|a| a == "--").unwrap_or(args.len())]
}
pub(crate) fn harness_args_end(argv: &[String]) -> usize {
    command(argv).map_or(0, |launch| launch.args) + harness_args(argv).len()
}

/// Codex permits global options before its subcommand; an option's value is never a selector.
fn codex_command_at(argv: &[String]) -> Result<usize> {
    let mut at = command(argv).map_or(1, |launch| launch.args);
    while let Some(arg) = argv.get(at).filter(|a| a.starts_with('-') && *a != "--") {
        let valued = matches!(
            arg.as_str(),
            "-c" | "--config"
                | "--enable"
                | "--disable"
                | "-m"
                | "--model"
                | "-p"
                | "--profile"
                | "--remote"
                | "--remote-auth-token-env"
                | "-s"
                | "--sandbox"
                | "-a"
                | "--ask-for-approval"
                | "-C"
                | "--cd"
                | "--add-dir"
                | "-i"
                | "--image"
                | "-o"
                | "--output-last-message"
                | "--output-schema"
                | "--local-provider"
                | "--thread-source"
        );
        ensure!(
            !valued || argv.get(at + 1).is_some(),
            "invalid Codex option: {arg} needs a value"
        );
        at += if valued { 2 } else { 1 };
    }
    Ok(at)
}
/// Whether a harness session was launched read-only, by the flags its adapter knows: Codex
/// `-s`/`--sandbox read-only` (or `-c sandbox_mode=read-only`), Claude `--permission-mode plan`. Such a
/// session is not asked to write project notes: its findings reach its main by message.
pub fn read_only(argv: &[String]) -> bool {
    // The launch flags end at `--`: what follows is the prompt, whatever it looks like.
    let flags = harness_args(argv);
    // (flag, value) pairs as `--flag value` or `--flag=value`, in order.
    let pairs = flags.iter().enumerate().filter_map(|(i, a)| {
        if !a.starts_with('-') {
            return None;
        }
        match a.split_once('=') {
            Some((flag, value)) => Some((flag, value)),
            None => Some((a.as_str(), flags.get(i + 1)?.as_str())),
        }
    });
    let kind = harness(argv);
    // The last word on the setting wins.
    let mut read_only = false;
    for (flag, value) in pairs {
        match (kind, flag) {
            ("codex", "--sandbox" | "-s") => read_only = value == "read-only",
            ("codex", "--config" | "-c") => {
                if let Some((key, setting)) = value.split_once('=')
                    && key.trim() == "sandbox_mode"
                {
                    read_only = setting.trim().trim_matches(['"', '\'']) == "read-only";
                }
            }
            ("claude", "--permission-mode") => read_only = value == "plan",
            _ => {}
        }
    }
    read_only
}

/// Whether the profile is a shell a person types into (a bash cell), not an agent or a program: a
/// shell by name with options only. `bash -c …` and `sh script.sh` run a program that a shell starts.
/// The name of the program a shell session runs (`bash`, `zsh`, …), as the shell names itself.
pub(crate) fn shell_name(argv: &[String]) -> Option<&str> {
    argv.iter()
        .map(String::as_str)
        .find(|a| *a != "env" && !env_assignment(a))
        .and_then(|a| Path::new(a).file_name())
        .and_then(|n| n.to_str())
        .map(|n| n.trim_start_matches('-'))
}
pub fn is_shell(argv: &[String]) -> bool {
    let mut args = argv
        .iter()
        .map(String::as_str)
        .skip_while(|a| *a == "env" || env_assignment(a));
    let named = args
        .next()
        .and_then(|a| Path::new(a).file_name())
        .and_then(|n| n.to_str())
        .is_some_and(|n| {
            matches!(
                n.trim_start_matches('-'),
                "bash" | "zsh" | "sh" | "dash" | "fish" | "ksh"
            )
        });
    named
        && args.all(|a| {
            a.strip_prefix("--").is_some()
                || a.strip_prefix('-')
                    .is_some_and(|flags| !flags.contains('c'))
        })
}
/// The harness a session's screen is read as: its own, or for a shell session the one a person
/// started in it (the pane process is `pid`), which is none for a bare shell.
pub(crate) fn live_harness_pid(a: &Agent, pid: &str) -> &'static str {
    let own = harness(&a.argv);
    if !own.is_empty() || !is_shell(&a.argv) {
        return own;
    }
    crate::foreground::of_pane(pid).map_or("", |f| f.harness)
}
/// Whether a shell session has no agent in front of it right now (read at the moment, not kept):
/// what is typed into it then runs as commands.
pub(crate) fn bare_shell_now(a: &Agent, run: &Run) -> bool {
    is_shell(&a.argv) && crate::foreground::of_pane_now(&run.pid).is_none()
}
/// While held, tmux drops keys typed into the pane: from pctl's last look at the box to its Enter,
/// which turns input on again in the same server step. Let go or dropped, input is on again, and a
/// server timer turns it on should pctl stop in between.
/// The hold is the pane's `@pctl_hold` id: its timer and its letting go touch only their own
/// hold, never a later sender's, and the Enter checks it is still on (`Core::write_in_front`).
struct InputHeld<'a> {
    core: &'a Core,
    pane: String,
    id: String,
    on: bool,
}
impl<'a> InputHeld<'a> {
    fn new(core: &'a Core, pane: &str) -> Result<Self> {
        Self::with_id(core, pane, crate::id())
    }
    fn with_id(core: &'a Core, pane: &str, id: String) -> Result<Self> {
        let back = Self::back(pane, &id);
        // `##`: the timer reads the hold when it fires, not when it is set.
        let timer = back.replace('#', "##");
        core.tm(&[
            "set-option",
            "-p",
            "-t",
            pane,
            "@pctl_hold",
            &id,
            ";",
            "select-pane",
            "-d",
            "-t",
            pane,
            ";",
            "run-shell",
            "-b",
            "-d",
            "3",
            "-C",
            &timer,
        ])?;
        Ok(InputHeld {
            core,
            pane: pane.into(),
            id,
            on: false,
        })
    }
    /// Input on again, if the pane's hold is still this one.
    fn back(pane: &str, id: &str) -> String {
        format!(
            "if-shell -F -t {pane} '#{{==:#{{@pctl_hold}},{id}}}' 'select-pane -e -t {pane} ; set-option -p -t {pane} -u @pctl_hold'"
        )
    }
    fn release(&mut self) {
        if !self.on {
            let (pane, id) = (&self.pane, &self.id);
            let _ = self.core.tm(&[
                "if-shell",
                "-F",
                "-t",
                pane,
                &format!("#{{==:#{{@pctl_hold}},{id}}}"),
                &format!("select-pane -e -t {pane} ; set-option -p -t {pane} -u @pctl_hold"),
            ]);
            self.on = true;
        }
    }
}
impl Drop for InputHeld<'_> {
    fn drop(&mut self) {
        self.release();
    }
}
/// Bytes tmux wrote to the pane's terminal that its program has not read yet; None if unreadable.
fn unread_input(core: &Core, pane: &str) -> Option<usize> {
    use std::os::unix::{fs::OpenOptionsExt, io::AsRawFd};
    let tty = core
        .tm(&["display-message", "-p", "-t", pane, "#{pane_tty}"])
        .ok()?;
    let tty = Path::new(tty.trim());
    if !tty.starts_with("/dev/") {
        return None;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(tty)
        .ok()?;
    let mut count: libc::c_int = 0;
    // SAFETY: FIONREAD stores one c_int through the pointer for this open descriptor.
    let status = unsafe { libc::ioctl(file.as_raw_fd(), libc::FIONREAD, &mut count) };
    usize::try_from(count).ok().filter(|_| status == 0)
}
/// One acknowledged paste can take seconds to paint on a loaded terminal. Observe it without
/// replaying; ordinary sends have a wall-clock bound independent of observation RPC cost.
const PASTE_SETTLE: Duration = Duration::from_secs(5);
/// Codex starting its MCP servers (seen up to ~2.5 s with 11 servers): text typed then waits in its
/// box and Enter takes effect when startup ends. A submission is followed through it this long.
const STARTUP_SETTLE: Duration = Duration::from_secs(30);
/// Two screen states a paste and its Enter may span: a harness that begins its startup between them
/// keeps the text and submits it when ready.
fn same_turn(before: &str, now: &str) -> bool {
    before == now || matches!((before, now), ("idle" | "starting", "idle" | "starting"))
}

enum TypedCleanup {
    Unchanged,
    EmptyBeforeErase,
    Cleared,
}

/// The visible grid and process read with a composer; no draft text crosses into a format.
pub(crate) enum InputRevision {
    Unavailable,
    Grid {
        fields: [u64; 5],
        marker: Option<(char, usize)>,
    },
}
type PromptObservation = (
    String,
    String,
    Option<Duration>,
    bool,
    Option<InputRevision>,
);
impl InputRevision {
    fn parse(before: &str, after: &str, marker: Option<(char, usize)>) -> Option<Self> {
        if before.starts_with(':') && after.starts_with(':') {
            return Some(Self::Unavailable);
        }
        if before != after {
            return None;
        }
        let fields = before
            .split(':')
            .map(str::parse)
            .collect::<Result<Vec<u64>, _>>()
            .ok()?;
        Some(Self::Grid {
            fields: fields.try_into().ok()?,
            marker,
        })
    }
    fn stamp(&self) -> Option<[u64; 5]> {
        match self {
            Self::Grid { fields, .. } => Some(*fields),
            Self::Unavailable => None,
        }
    }
    fn follows_dialog(&self, record: &Value) -> bool {
        let Ok(prior) = serde_json::from_value::<[u64; 5]>(record["dialog_revision"].clone())
        else {
            return false;
        };
        self.stamp()
            .is_some_and(|now| now[4] == prior[4] && now[0] > prior[0])
    }
    pub(crate) fn condition(&self) -> String {
        let Self::Grid {
            fields,
            marker: Some(marker),
        } = self
        else {
            return "0".into();
        };
        let [generation, width, height, alternate, pid] = fields;
        let (marker, row) = marker;
        format!(
            "#{{&&:#{{==:#{{pane_output_generation}}:#{{pane_width}}:#{{pane_height}}:#{{alternate_on}}:#{{pane_pid}},{generation}:{width}:{height}:{alternate}:{pid}}},#{{&&:#{{==:#{{C:*{marker}*}},{row}}},#{{&&:#{{==:#{{pane_dead}},0}},#{{&&:#{{==:#{{pane_in_mode}},0}},#{{==:#{{synchronize-panes}},0}}}}}}}}}}"
        )
    }
}
impl Core {
    /// `live_harness_pid` for a caller that has no pane process at hand.
    pub(crate) fn live_harness(&self, a: &Agent) -> &'static str {
        let own = harness(&a.argv);
        if !own.is_empty() || !is_shell(&a.argv) {
            return own;
        }
        let Ok(r) = self.registry() else { return own };
        r.runs
            .iter()
            .find(|x| x.agent_id == a.id)
            .map_or(own, |x| live_harness_pid(a, &x.pid))
    }
}
/// `env`'s `NAME=VALUE` setting (a command-line option like `--model=x` is not one).
fn env_assignment(arg: &str) -> bool {
    arg.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && name
                .chars()
                .enumerate()
                .all(|(i, c)| c.is_ascii_alphabetic() || c == '_' || (i > 0 && c.is_ascii_digit()))
    })
}
/// A conversation ID PCTL stores and passes on a command line: Claude UUIDs, Codex thread IDs and
/// OpenCode session IDs (which opencode requires to start with `ses`) all fit.
fn conversation_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('-')
        && id.len() <= 128
        && id
            .chars()
            .all(|x| x.is_ascii_alphanumeric() || x == '-' || x == '_')
}
/// OpenCode IDs use 12 descending timestamp hex digits followed by 14 base62 characters.
/// The free gateway rejected PCTL's former UUID suffix, despite the session API accepting it.
fn opencode_id() -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let timestamp = !(millis * 4096 + 1) & 0xffff_ffff_ffff;
    let alphabet = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let suffix: String = Uuid::new_v4().as_bytes()[..14]
        .iter()
        .map(|byte| char::from(alphabet[usize::from(*byte) % alphabet.len()]))
        .collect();
    format!("ses_{timestamp:012x}{suffix}")
}
/// A harness's data folder for a profile: the variable `var`, else `HOME/<sub>`, as the profile's
/// own `env NAME=VALUE` settings give them, then this process's environment.
fn harness_home(argv: &[String], var: &str, sub: &str) -> PathBuf {
    profile_path(argv, var)
        .unwrap_or_else(|| profile_path(argv, "HOME").unwrap_or_default().join(sub))
}
fn profile_path(argv: &[String], name: &str) -> Option<PathBuf> {
    argv.iter()
        .take_while(|a| *a == "env" || env_assignment(a))
        .filter_map(|a| a.strip_prefix(name)?.strip_prefix('=').map(PathBuf::from))
        .last()
        .or_else(|| std::env::var_os(name).map(PathBuf::from))
        .filter(|p| !p.as_os_str().is_empty())
}
fn agent_on_state(argv: &[String]) -> PathBuf {
    profile_path(argv, "AGENT_ON_STATE")
        .unwrap_or_else(|| harness_home(argv, "XDG_STATE_HOME", ".local/state").join("agent-on"))
}
pub(crate) fn effective_cwd(argv: &[String], cwd: &str) -> Result<String> {
    let Some(task) = command(argv).and_then(|launch| launch.task) else {
        return Ok(cwd.into());
    };
    let checkout = profile_path(argv, "AGENT_ON_CHECKOUT").or_else(|| {
        let exe = Path::new(&argv[executable_at(argv)?]);
        let path = if exe.components().count() > 1 {
            fs::canonicalize(Path::new(cwd).join(exe)).ok()?
        } else {
            std::env::split_paths(&profile_path(argv, "PATH")?).find_map(|dir| fs::canonicalize(Path::new(cwd).join(dir).join(exe)).ok())?
        };
        path.parent()?.parent().map(Path::to_path_buf)
    }).context("launcher_task_unsupported: cannot resolve the selected checkout; set AGENT_ON_CHECKOUT to the checkout used by agent-on")?;
    let ledger = Path::new(cwd).join(checkout).join("knowledge/tasks.jsonl");
    let file = fs::File::open(&ledger).with_context(|| {
        format!(
            "launcher_task_unsupported: cannot read {}",
            ledger.display()
        )
    })?;
    ensure!(
        file.metadata()?.len() <= 16 * 1024 * 1024,
        "launcher_task_unsupported: task ledger exceeds 16 MiB"
    );
    let mut worktree = None;
    for line in BufReader::new(file).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let event: Value = serde_json::from_str(&line)
            .context("launcher_task_unsupported: invalid task ledger")?;
        if event["task_id"] == task && event["event"] == "created" {
            worktree = event["worktree"].as_str().map(PathBuf::from);
        }
    }
    let path = worktree.filter(|p| p.is_absolute()).with_context(|| {
        format!("launcher_task_unsupported: no worktree for selected task {task:?}")
    })?;
    let path = fs::canonicalize(path)
        .context("launcher_task_unsupported: selected task worktree is unavailable")?;
    ensure!(
        path.is_dir(),
        "launcher_task_unsupported: selected task worktree is not a directory"
    );
    Ok(path.to_string_lossy().into_owned())
}
pub(crate) fn claude_home(argv: &[String]) -> PathBuf {
    if is_agent_on(argv) {
        let native = command(argv).is_some_and(|launch| launch.native);
        if !native {
            return agent_on_state(argv).join("claude-config");
        }
        return profile_path(argv, "HOME")
            .unwrap_or_default()
            .join(".claude");
    }
    harness_home(argv, "CLAUDE_CONFIG_DIR", ".claude")
}
/// Codex-on resumes only an exact, unambiguous ID in its durable homes, never the native store.
pub(crate) fn codex_home(argv: &[String], id: Option<&str>) -> Result<Option<PathBuf>> {
    if !is_agent_on(argv) {
        return Ok(Some(harness_home(argv, "CODEX_HOME", ".codex")));
    }
    let Some(id) = id.filter(|id| conversation_id(id)) else {
        return Ok(None);
    };
    Ok(launcher_rollout(argv, id)?.map(|(root, _)| root))
}
fn launcher_rollout(argv: &[String], id: &str) -> Result<Option<(PathBuf, CodexRollout)>> {
    let homes = agent_on_state(argv).join("codex-homes");
    let mut found: Option<(PathBuf, PathBuf)> = None;
    let mut visited = 0;
    for e in fs::read_dir(homes).into_iter().flatten().flatten() {
        let root = e.path().join("codex-home");
        let mut stack = vec![(root.join("sessions"), 0)];
        while let Some((dir, depth)) = stack.pop() {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                visited += 1;
                ensure!(
                    visited <= 50_000,
                    "conversation_unknown: launcher rollout search exceeds 50000 entries"
                );
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    ensure!(
                        depth < 32,
                        "conversation_unknown: launcher rollout search exceeds 32 directories"
                    );
                    stack.push((entry.path(), depth + 1));
                } else if kind.is_file()
                    && entry
                        .file_name()
                        .to_str()
                        .is_some_and(|n| crate::rollout::matches(n, id))
                {
                    found = match found.take() {
                        None => Some((root.clone(), entry.path())),
                        Some((previous_root, previous)) if previous_root == root => {
                            let selected = crate::rollout::choose_pair(previous, entry.path())
                                .context(format!(
                                    "conversation_unknown: ambiguous launcher rollouts for {id}"
                                ))?;
                            Some((root.clone(), selected))
                        }
                        Some(_) => anyhow::bail!(
                            "conversation_unknown: ambiguous launcher rollouts for {id}"
                        ),
                    };
                }
            }
        }
    }
    Ok(found.and_then(|(root, path)| {
        codex_rollout(path)
            .filter(|rollout| rollout.id == id)
            .map(|rollout| (root, rollout))
    }))
}
pub(crate) fn launcher_rollout_path(argv: &[String], id: &str) -> Result<Option<PathBuf>> {
    Ok(launcher_rollout(argv, id)?.map(|(_, rollout)| rollout.path))
}
fn require_profile_rollout(argv: &[String], id: &str) -> Result<CodexRollout> {
    if is_agent_on(argv) {
        return launcher_rollout(argv, id)?
            .map(|(_, rollout)| rollout)
            .context("conversation_unknown: no valid rollout in the launcher's session store");
    }
    let root = codex_home(argv, Some(id))?
        .context("conversation_unknown: no unambiguous rollout in the launcher's session store")?;
    require_codex_rollout(&root, id)
}
/// Whether Qwen Code has saved conversation `id`: `projects/<cwd>/chats/<id>.jsonl` under its home.
fn qwen_saved(argv: &[String], id: &str) -> bool {
    let projects = harness_home(argv, "QWEN_HOME", ".qwen").join("projects");
    conversation_id(id)
        && fs::read_dir(projects)
            .into_iter()
            .flatten()
            .flatten()
            .any(|p| p.path().join("chats").join(format!("{id}.jsonl")).is_file())
}
/// Command line for a new run. Claude and OpenCode get a fixed session ID on first start and resume
/// it afterwards; Codex resumes its discovered thread. Profiles that already pick a conversation
/// themselves are left alone.
pub(crate) fn launch_argv(r: &mut Registry, agent: &str) -> Result<Vec<String>> {
    let a = r
        .agents
        .iter_mut()
        .find(|a| a.id == agent)
        .context("agent not found")?;
    effective_cwd(&a.argv, &a.cwd)?;
    if let Some(other) = a.conversation_foreign() {
        bail!(
            "conversation_unknown: {}'s saved conversation belongs to {other}, not {}; pass --new for a fresh one",
            a.name,
            harness(&a.argv)
        );
    }
    if let Some(c) = a.conversation.as_deref().filter(|c| !conversation_id(c)) {
        bail!(
            "conversation_unknown: {}'s saved conversation {c:?} is not a valid ID; pass --new for a fresh one",
            a.name
        );
    }
    let mut argv = a.argv.clone();
    if harness(&argv) == "claude"
        && a.name.chars().count() <= 200
        && a.name.trim() == a.name
        && !argv.iter().any(|arg| arg == "--")
    {
        // Claude takes the last name; leave option values for its own parser.
        argv.extend(["--name".into(), a.name.clone()]);
    }
    let chooses = |flags: &[&str]| {
        harness_args(&argv)
            .iter()
            .any(|x| flags.contains(&x.split('=').next().unwrap_or(x)))
    };
    let session_flag = |argv: &mut Vec<String>, flag: &str, id: String| {
        let at = harness_args_end(argv);
        argv.splice(at..at, [flag.to_string(), id]);
    };
    match harness(&argv) {
        // Qwen Code takes the same session flags as Claude Code.
        "claude" | "qwen" if !chooses(&["-r", "--resume", "-c", "--continue", "--session-id"]) => {
            match &a.conversation {
                // Qwen saves a chat only on its first message and refuses --resume before that.
                Some(c) if harness(&argv) == "qwen" && !qwen_saved(&argv, c) => {
                    session_flag(&mut argv, "--session-id", c.clone())
                }
                Some(c) => session_flag(&mut argv, "--resume", c.clone()),
                None => {
                    let c = Uuid::new_v4().to_string();
                    session_flag(&mut argv, "--session-id", c.clone());
                    a.set_conversation(Some(c));
                }
            }
        }
        // OpenCode accepts any ID starting with "ses" and creates the session when the ID is new.
        "opencode" if !chooses(&["-c", "--continue", "-s", "--session"]) => match &a.conversation {
            Some(c) => argv.extend(["--session".into(), c.clone()]),
            None => {
                let c = opencode_id();
                argv.extend(["--session".into(), c.clone()]);
                a.set_conversation(Some(c));
            }
        },
        // Hermes resumes by title; `--create-if-missing` makes the session on first start.
        "hermes"
            if argv.iter().any(|x| x == "chat")
                && !chooses(&["-r", "--resume", "-c", "--continue"]) =>
        {
            let c = a
                .conversation
                .clone()
                .unwrap_or_else(|| format!("pctl-{}", Uuid::new_v4()));
            a.set_conversation(Some(c.clone()));
            argv.extend(["--continue".into(), c, "--create-if-missing".into()]);
        }
        "kimi" if !kimi_selects_session(&argv) => {
            check_kimi_resume(a)?;
            if let Some(c) = &a.conversation {
                argv.extend(["--session".into(), c.clone()]);
            }
        }
        "codex" => {
            let selected = codex_command_at(&argv)?;
            if let Some(c) = &a.conversation
                && argv.get(selected).map(String::as_str) != Some("resume")
            {
                let at = command(&argv).map_or(1, |launch| launch.args);
                argv.splice(at..at, ["resume".to_string(), c.clone()]);
            }
        }
        _ => {}
    }
    Ok(argv)
}
/// Whether starting this profile again would land in a fresh conversation by accident: a
/// Claude/Codex/OpenCode profile whose conversation PCTL does not know and that does not pick one
/// itself.
/// Claude's transcript folder for `cwd`, when this computer has Claude's transcript store at all (a
/// computer without it cannot be asked, and nothing is judged).
fn claude_transcripts(argv: &[String], cwd: &str) -> Result<Option<PathBuf>> {
    let cwd = effective_cwd(argv, cwd)?;
    let projects = claude_home(argv).join("projects");
    Ok(projects
        .is_dir()
        .then(|| projects.join(crate::find::transcripts::slug(&cwd))))
}
/// A fresh native conversation has no user record yet. Its first submission needs a native
/// receipt: an empty startup redraw alone cannot prove the editor consumed Enter.
struct FirstSubmission {
    path: PathBuf,
    offset: u64,
}
impl FirstSubmission {
    fn claude(a: &Agent, started: u64, first_turn: bool) -> Result<Option<Self>> {
        if harness(&a.argv) != "claude" {
            return Ok(None);
        }
        let Some(id) = a.conversation.as_deref() else {
            return Ok(None);
        };
        let Some(dir) = claude_transcripts(&a.argv, &a.cwd)? else {
            return Ok(None);
        };
        let path = dir.join(format!("{id}.jsonl"));
        let raw = match fs::File::open(&path) {
            Ok(file) => {
                if file.metadata()?.len() > 1024 * 1024 {
                    return Ok(None);
                }
                let mut raw = Vec::new();
                file.take(1024 * 1024).read_to_end(&mut raw)?;
                raw
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !first_turn && crate::now().saturating_sub(started) >= 120 {
                    return Ok(None);
                }
                Vec::new()
            }
            Err(e) => return Err(e.into()),
        };
        if raw.split(|b| *b == b'\n').any(|line| {
            serde_json::from_slice::<Value>(line).is_ok_and(|v| canonical_user(&v).is_some())
        }) {
            return Ok(None);
        }
        Ok(Some(Self {
            path,
            offset: raw.len() as u64,
        }))
    }
    fn received(&self, text: &str) -> bool {
        let read = || -> Result<Vec<u8>> {
            let mut file = fs::File::open(&self.path)?;
            file.seek(SeekFrom::Start(self.offset))?;
            let mut raw = Vec::new();
            file.take(1024 * 1024).read_to_end(&mut raw)?;
            Ok(raw)
        };
        read().is_ok_and(|raw| {
            raw.split_inclusive(|b| *b == b'\n').any(|line| {
                line.ends_with(b"\n")
                    && serde_json::from_slice::<Value>(line).is_ok_and(|v| {
                        canonical_user(&v).is_some_and(|content| {
                            content.trim() == text.trim()
                                || unwrap_native_paste(&content)
                                    .is_some_and(|pasted| pasted.trim() == text.trim())
                        })
                    })
            })
        })
    }
}
fn canonical_user(v: &Value) -> Option<String> {
    if v["type"] != "user"
        || v["isSidechain"] == true
        || v["isMeta"] == true
        || v["message"]["role"] != "user"
        || v["uuid"].as_str().is_none_or(str::is_empty)
    {
        return None;
    }
    let content = &v["message"]["content"];
    if let Some(text) = content.as_str() {
        return Some(text.to_string());
    }
    let parts = content.as_array()?;
    // Tool results and mixed blocks do not witness a submitted text prompt.
    parts
        .iter()
        .map(|part| {
            (part["type"] == "text")
                .then(|| part["text"].as_str())
                .flatten()
        })
        .collect::<Option<Vec<_>>>()
        .map(|parts| parts.join(""))
}
fn unwrap_native_paste(content: &str) -> Option<&str> {
    let rest = content.strip_prefix("\n\n<pasted_content id=\"")?;
    let (id, rest) = rest.split_once("\">\n")?;
    rest.strip_suffix(&format!("\n</pasted_content id=\"{id}\">\n"))
}
/// The transcripts in a Claude folder: ID and modification time, newest first.
/// Say in the answer which conversation a start adopted.
fn with_adopted(mut v: Value, adopted: Option<String>) -> Value {
    if let Some(id) = adopted {
        v["conversation_adopted"] = json!(format!("adopted {id} (written by the last run)"));
    }
    v
}
fn claude_written(dir: &Path) -> Vec<(String, u64)> {
    let mut out: Vec<(String, u64)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_suffix(".jsonl")?.to_string();
            let at = e
                .metadata()
                .ok()?
                .modified()
                .ok()?
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_secs();
            conversation_id(&id).then_some((id, at))
        })
        .collect();
    out.sort_by_key(|a| std::cmp::Reverse(a.1));
    out
}
fn conversation_unknown(a: &Agent) -> bool {
    if harness(&a.argv) == "kimi" {
        return a.conversation.is_none() && !kimi_selects_session(&a.argv);
    }
    let own = harness(&a.argv) == "opencode";
    let picks = harness_args(&a.argv).iter().any(|x| {
        [
            "-r",
            "--resume",
            "-c",
            "--continue",
            "--session-id",
            "resume",
        ]
        .contains(&x.as_str())
            // `-s` is OpenCode's --session; for Codex it is --sandbox.
            || (own && ["-s", "--session"].contains(&x.as_str()))
    });
    !harness(&a.argv).is_empty() && a.conversation.is_none() && !picks
}
struct CodexRollout {
    id: String,
    cwd: String,
    path: PathBuf,
    file: fs::File,
    creation: Option<(u64, &'static str)>,
}
fn codex_rollout(path: PathBuf) -> Option<CodexRollout> {
    let f = fs::File::open(&path).ok()?;
    let mut line = String::new();
    let reader = crate::rollout::reader(&path, &f).ok()?;
    BufReader::new(reader.take(4 << 20))
        .read_line(&mut line)
        .ok()?;
    let v: Value = serde_json::from_str(&line).ok()?;
    let (id, cwd) = (v["payload"]["id"].as_str()?, v["payload"]["cwd"].as_str()?);
    if v["type"] != "session_meta"
        || id.is_empty()
        || id.len() > 128
        || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        || !conversation_id(id)
        || !path.file_name()?.to_str()?.starts_with("rollout-")
        || !crate::rollout::matches(path.file_name()?.to_str()?, id)
    {
        return None;
    }
    Some(CodexRollout {
        id: id.into(),
        cwd: cwd.into(),
        path,
        file: f,
        creation: None,
    })
}
fn same_rollout_file(rollout: &CodexRollout) -> bool {
    let (Ok(held), Ok(current)) = (rollout.file.metadata(), fs::metadata(&rollout.path)) else {
        return false;
    };
    held.dev() == current.dev() && held.ino() == current.ino()
}
fn checked_codex_pick(mut found: Vec<CodexRollout>) -> Option<CodexRollout> {
    if found.len() != 1 {
        return None;
    }
    let rollout = found.pop()?;
    same_rollout_file(&rollout).then_some(rollout)
}
fn rollout_creation(rollout: &CodexRollout) -> Option<(u64, &'static str)> {
    let metadata = rollout.file.metadata().ok()?;
    let native = metadata
        .created()
        .ok()
        .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
        .map(|at| (at.as_secs(), "file metadata birth time"));
    #[cfg(target_os = "linux")]
    let creation = native.or_else(|| linux_file_birth(&rollout.file, &metadata));
    #[cfg(not(target_os = "linux"))]
    let creation = native;
    if !same_rollout_file(rollout) {
        return None;
    }
    creation.filter(|(at, _)| *at > 0)
}
#[cfg(target_os = "linux")]
fn parse_file_birth(text: &str, metadata: &fs::Metadata) -> Option<u64> {
    let mut fields = text.split_whitespace();
    let at: u64 = fields.next()?.parse().ok()?;
    let device: u64 = fields.next()?.parse().ok()?;
    let inode: u64 = fields.next()?.parse().ok()?;
    (at > 0 && device == metadata.dev() && inode == metadata.ino() && fields.next().is_none())
        .then_some(at)
}
#[cfg(target_os = "linux")]
fn linux_file_birth(file: &fs::File, metadata: &fs::Metadata) -> Option<(u64, &'static str)> {
    use std::os::fd::AsRawFd;
    // musl lacks Metadata::created. Query the held object, never a guessed mtime or an
    // unbound pathname. GNU stat reports zero when the filesystem has no birth time.
    let fd = format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd());
    for (program, source) in [
        ("/usr/bin/stat", "/usr/bin/stat %W on held fd"),
        ("/bin/stat", "/bin/stat %W on held fd"),
    ] {
        let mut command = crate::child_command(program);
        command
            .args(["-L", "-c", "%W %d %i", "--"])
            .arg(&fd)
            .env_clear()
            .env("LC_ALL", "C");
        // Both stdout and child exit are bounded: at most 250 ms for each phase.
        let Some(output) =
            crate::clipboard::output_within(command, 256, Duration::from_millis(250)).ok()?
        else {
            continue;
        };
        let at = parse_file_birth(std::str::from_utf8(&output).ok()?, metadata)?;
        return Some((at, source));
    }
    None
}

fn saved_codex_rollout(root: &Path, id: &str) -> Option<CodexRollout> {
    let paths: Vec<_> = ["sessions", "archived_sessions"]
        .iter()
        .flat_map(|dir| recent_files(&root.join(dir), 0, 3, true))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| crate::rollout::matches(n, id))
        })
        .filter(|p| codex_rollout(p.clone()).is_some_and(|r| r.id == id))
        .collect();
    let selected = crate::rollout::choose_best(&paths, None)?;
    codex_rollout(selected)
}
fn require_codex_rollout(root: &Path, id: &str) -> Result<CodexRollout> {
    saved_codex_rollout(root, id).with_context(|| format!(
        "conversation_unknown: Codex rollout {id:?} is missing or invalid under {}/sessions and {}/archived_sessions; restore the rollout or use session start/restart --new for a fresh conversation (check HOME/CODEX_HOME)",
        root.display(), root.display()))
}
fn check_codex_resume(argv: &[String], conversation: Option<&str>, cwd: &str) -> Result<()> {
    if harness(argv) == "codex" {
        let at = codex_command_at(argv)?;
        let id = if argv.get(at).map(String::as_str) == Some("resume") {
            argv.get(at + 1)
                .map(String::as_str)
                .filter(|id| !id.starts_with('-'))
        } else {
            conversation
        };
        if let Some(id) = id {
            let rollout = require_profile_rollout(argv, id)?;
            if is_agent_on(argv) {
                ensure!(
                    rollout.cwd == effective_cwd(argv, cwd)?,
                    "conversation_unknown: launcher rollout cwd does not match the selected worktree"
                );
            }
        }
    }
    Ok(())
}
fn kimi_root(argv: &[String]) -> PathBuf {
    harness_home(argv, "KIMI_CODE_HOME", ".kimi-code")
}
/// Snapshot directories, not just index rows: native index publication can lag creation.
pub(crate) fn kimi_existing_ids(a: &Agent) -> Option<BTreeSet<String>> {
    let root = kimi_root(&a.argv).join("sessions");
    let mut pending = vec![root.clone()];
    let mut ids = BTreeSet::new();
    let mut scanned = 0;
    while let Some(dir) = pending.pop() {
        scanned += 1;
        if scanned > 65_536 {
            return None;
        }
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if dir == root && e.kind() == std::io::ErrorKind::NotFound => return Some(ids),
            Err(_) => return None,
        };
        for entry in entries {
            let entry = entry.ok()?;
            if entry.file_type().ok()?.is_dir() {
                if let Some(id) = entry.file_name().to_str().filter(|id| conversation_id(id)) {
                    ids.insert(id.to_string());
                }
                pending.push(entry.path());
            }
        }
    }
    Some(ids)
}
fn kimi_selects_session(argv: &[String]) -> bool {
    harness_args(argv).iter().any(|a| {
        matches!(
            a.split('=').next(),
            Some("-S" | "--session" | "-c" | "--continue")
        )
    })
}
/// Only native index entries for this cwd whose directory stays inside this profile's store.
fn kimi_sessions(a: &Agent) -> Option<Vec<(String, PathBuf)>> {
    let root = kimi_root(&a.argv);
    let sessions = root.join("sessions").canonicalize().ok()?;
    let index = fs::File::open(root.join("session_index.jsonl")).ok()?;
    let mut text = String::new();
    index.take((4 << 20) + 1).read_to_string(&mut text).ok()?;
    if text.len() > 4 << 20 {
        return None;
    }
    let mut found = vec![];
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let v: Value = serde_json::from_str(line).ok()?;
        let (Some(id), Some(dir)) = (v["sessionId"].as_str(), v["sessionDir"].as_str()) else {
            continue;
        };
        if v["workDir"] != a.cwd.as_str() || !conversation_id(id) {
            continue;
        }
        let Ok(dir) = Path::new(dir).canonicalize() else {
            continue;
        };
        if dir.starts_with(&sessions) && dir.file_name().is_some_and(|n| n == id) && dir.is_dir() {
            let entry = (id.into(), dir);
            if !found.contains(&entry) {
                found.push(entry);
            }
        }
    }
    Some(found)
}
fn check_kimi_resume(a: &Agent) -> Result<()> {
    if harness(&a.argv) == "kimi"
        && !kimi_selects_session(&a.argv)
        && let Some(id) = &a.conversation
    {
        ensure!(
            kimi_sessions(a).is_some_and(|entries| entries.iter().any(|(saved, _)| saved == id)),
            "conversation_unknown: {}'s Kimi session {id} is missing or invalid in {}; restore its native session or pass --new",
            a.name,
            kimi_root(&a.argv).display()
        );
    }
    Ok(())
}
/// Cwd/time is fallback evidence, not process ownership; another matching profile stays ambiguous.
fn discover_kimi(r: &Registry, a: &Agent, run: &Run) -> Option<String> {
    let existing: BTreeSet<String> =
        serde_json::from_value(run.extra.get("kimi_existing_ids")?.clone()).ok()?;
    let root = kimi_root(&a.argv).canonicalize().ok()?;
    if kimi_selects_session(&a.argv)
        || r.agents.iter().any(|other| {
            other.id != a.id
                && harness(&other.argv) == "kimi"
                && other.cwd == a.cwd
                && other.conversation.is_none()
                && kimi_root(&other.argv).canonicalize().ok().as_ref() == Some(&root)
        })
    {
        return None;
    }
    let mut found = vec![];
    for (id, dir) in kimi_sessions(a)? {
        if existing.contains(&id)
            || r.agents
                .iter()
                .any(|other| other.id != a.id && other.conversation.as_ref() == Some(&id))
        {
            continue;
        }
        let file = fs::File::open(dir).ok()?;
        let metadata = file.metadata().ok()?;
        let made = metadata
            .created()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|t| t.as_secs());
        #[cfg(target_os = "linux")]
        let made = made.or_else(|| linux_file_birth(&file, &metadata).map(|t| t.0));
        if made.is_some_and(|t| t >= run.started_at) {
            found.push(id);
        }
    }
    (found.len() == 1).then(|| found.remove(0))
}
/// Fallback: one filename/header-verified rollout created for this cwd after the run started.
/// This is cwd/time evidence, not proof that this process wrote the file; ambiguity stays unknown.
fn discover_codex(r: &Registry, a: &Agent, run: &Run, root: &Path) -> Option<CodexRollout> {
    let since = run.started_at;
    let taken: Vec<_> = r
        .agents
        .iter()
        .filter(|o| o.id != a.id)
        .filter_map(|o| o.conversation.as_deref())
        .collect();
    let mut found = vec![];
    for path in recent_files(&root.join("sessions"), since, 3, false) {
        let Some(mut rollout) = codex_rollout(path) else {
            continue;
        };
        if rollout.cwd != a.cwd || taken.contains(&rollout.id.as_str()) {
            continue;
        }
        // Unknown creation/path identity cannot disambiguate a matching rollout.
        let creation = rollout_creation(&rollout)?;
        if creation.0 < since {
            continue;
        }
        rollout.creation = Some(creation);
        found.push(rollout);
        if found.len() > 1 {
            return None;
        }
    }
    checked_codex_pick(found)
}
/// Files under `root` (YYYY/MM/DD layout) modified at or after `since`.
fn recent_files(root: &Path, since: u64, depth: usize, include_compressed: bool) -> Vec<PathBuf> {
    let modified = |p: &Path| {
        fs::metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs())
    };
    let Ok(entries) = fs::read_dir(root) else {
        return vec![];
    };
    let mut out = vec![];
    for e in entries.flatten() {
        let p = e.path();
        // Only a file's own mtime counts: adding a day folder does not touch the year folder.
        if depth > 0 && p.is_dir() {
            out.extend(recent_files(&p, since, depth - 1, include_compressed));
        } else if p.is_file()
            && (p.extension().is_some_and(|x| x == "jsonl")
                || (include_compressed && p.to_string_lossy().ends_with(".jsonl.zst")))
            && modified(&p) >= since
        {
            out.push(p);
        }
    }
    out
}
/// Drop ANSI CSI sequences (colors) and OSC strings (hyperlinks) from a captured line.
pub(crate) fn plain(raw: &str) -> String {
    let mut out = String::new();
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.next() {
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}
/// Screen-derived activity from a colored capture (`capture-pane -e`).
/// Working signs seen on real sessions (2026-10-15): Codex "• Working (6s • esc to interrupt)"
/// and a braille spinner in the pane title; Claude Code 2.1 a spinner line ("✢ Vibing…") before
/// text streams, and a dimmed input prompt "❯" for the whole turn (default color when idle).
// shortcut: the dimmed-prompt cue is Claude Code's rendering, not an API; if a Claude update
// breaks it, report state from UserPromptSubmit/Stop hooks the way `session hook` does.
#[derive(serde::Serialize)]
struct Activity {
    status: &'static str,
    rule: String,
    row: Option<usize>,
    text: Option<String>,
    considered_rows: Vec<ScreenRow>,
    pane_title: String,
}
#[derive(serde::Serialize)]
struct ScreenRow {
    row: usize,
    text: String,
}
fn activity(harness: &str, raw: &str, title: &str) -> &'static str {
    activity_reason(harness, raw, title).status
}
fn activity_reason(harness: &str, raw: &str, title: &str) -> Activity {
    let rows: Vec<_> = raw
        .lines()
        .enumerate()
        .map(|(i, l)| (i + 1, l, plain(l).trim().to_lowercase()))
        .filter(|(_, _, l)| !l.is_empty())
        .collect();
    let tail = &rows[rows.len().saturating_sub(12)..];
    let decide = |status, rule: String, matched: Option<usize>| Activity {
        status,
        rule,
        row: matched.map(|i| tail[i].0),
        text: matched.map(|i| plain(tail[i].1)),
        considered_rows: tail
            .iter()
            .map(|(row, raw, _)| ScreenRow {
                row: *row,
                text: plain(raw),
            })
            .collect(),
        pane_title: title.into(),
    };
    if harness == "hermes"
        && hermes_model_picker(&raw.lines().map(plain).collect::<Vec<_>>()).is_some()
    {
        return decide("blocked", "hermes_model_picker".into(), None);
    }
    if harness == "hermes" && hermes_secret_prompt(raw) {
        let status = if hermes_credential_frame(raw)
            || hermes_picker(tail, None).is_some()
            || hermes_asks(tail, None).is_some()
        {
            "blocked"
        } else {
            "unknown"
        };
        return decide(status, "hermes_computer_only".into(), None);
    }
    if harness == "hermes"
        && let Some((row, working)) =
            hermes_modern_composer(&raw.lines().map(str::to_string).collect::<Vec<_>>())
    {
        return Activity {
            row: Some(row + 1),
            text: raw.lines().nth(row).map(plain),
            ..decide(
                if working { "working" } else { "idle" },
                "hermes_composer".into(),
                None,
            )
        };
    }
    let input_row = |lines: &Rows<'_>| {
        (0..lines.len()).rev().find(|&i| {
            // Kimi Code echoes the person's prompts as "❯ …"; its own box row is "│ >".
            if harness == "kimi" {
                return lines[i].2.starts_with("│ >");
            }
            lines[i].2.starts_with(['❯', '›', '»'])
                && not_a_choice(row_above(lines, i), &lines[i].2)
        })
    };
    let input = input_row(tail);
    let below = input.map_or(0, |i| i + 1);
    // A live OpenCode working bar closes its composer and tool output above it.
    // Unknown controls after that boundary still use the generic blocked rules below.
    let below = if harness == "opencode" && opencode_footer(tail, input).is_some() {
        tail.iter()
            .rposition(|(_, _, line)| line.starts_with('╹'))
            .map_or(below, |i| i + 1)
    } else {
        below
    };
    let dialog_text = tail[below..]
        .iter()
        .map(|(_, _, l)| l.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if lock_dialog_key("r", &dialog_text) {
        let row = tail
            .iter()
            .enumerate()
            .skip(below)
            .find(|(_, (_, _, l))| l.contains("open in another app"))
            .map(|(i, _)| i);
        return decide("blocked", "codex thread open in another app".into(), row);
    }
    let spinner = title
        .chars()
        .next()
        .is_some_and(|c| ('\u{2801}'..='\u{28ff}').contains(&c) || "◐◓◑◒".contains(c));
    // Codex 0.164 starting (MCP servers), read by place, never from transcript words: its welcome
    // is the first block (only its header above it, only its command list below it, then at most
    // the status row "• Starting MCP servers (3/11): …" right over the box), and it is busy: the
    // title spins, that status row stands, or a row under the box says "tab to queue message".
    // Text typed then waits in the box and is submitted when startup ends. A menu is still a menu.
    if harness == "codex"
        && let Some(busy) = codex_starting(&rows, spinner)
    {
        if let Some(i) = (below..tail.len()).find(|&i| menu_row(&tail[i].2)) {
            return decide("blocked", "numbered menu".into(), Some(i));
        }
        return Activity {
            row: busy.map(|i| rows[i].0),
            text: busy.map(|i| plain(rows[i].1)),
            ..decide("starting", "codex startup".into(), None)
        };
    }
    // A numbered choice under the cursor waits for a person, whatever the title shows.
    if let Some(i) = (below..tail.len()).find(|&i| menu_row(&tail[i].2)) {
        return decide("blocked", "numbered menu".into(), Some(i));
    }
    let after_input = &rows[input_row(&rows).map_or(0, |i| i + 1)..];
    let controls: Vec<_> = after_input.iter().map(|(_, _, l)| l.clone()).collect();
    if let Some((i, QuestionKind::OpenCode | QuestionKind::Codex)) = live_question_footer(&controls)
    {
        return Activity {
            status: "blocked",
            rule: "question controls".into(),
            row: Some(after_input[i].0),
            text: Some(plain(after_input[i].1)),
            considered_rows: after_input
                .iter()
                .map(|(row, raw, _)| ScreenRow {
                    row: *row,
                    text: plain(raw),
                })
                .collect(),
            pane_title: title.into(),
        };
    }
    if spinner {
        return decide("working", "spinner in pane title".into(), None);
    }
    let (before_dialogs, after_dialogs) = cues(harness);
    for (rule, status, at) in before_dialogs {
        if let Some(i) = at(tail, input) {
            return decide(status, (*rule).into(), Some(i));
        }
    }
    // Without an input row, prose needs dialog controls before question words count.
    let dialog = tail[below..].iter().any(|(_, _, l)| {
        menu_row(l)
            || trust_choice(l)
            || l.contains("enter to confirm")
            || l.contains("esc to cancel")
            || l.contains("enter confirm")
            || (l.contains("allow once") && l.contains("reject"))
            || l.contains("(y/n)")
            || l.contains("[y/n]")
    });
    for (i, (_, _, l)) in tail.iter().enumerate().skip(below) {
        if menu_row(l) {
            return decide("blocked", "numbered menu".into(), Some(i));
        }
        if (input.is_some() || dialog)
            && let Some(word) = [
                "do you want to",
                "would you like to",
                "allow command",
                "approve",
                "enter to confirm",
                "esc to cancel",
                "trust this folder",
                "permission required",
                "enter confirm",
            ]
            .iter()
            .find(|word| l.contains(**word))
        {
            let scope = if input.is_some() {
                "below the last input row"
            } else {
                "in dialog"
            };
            return decide(
                "blocked",
                format!("question word {word:?} {scope}"),
                Some(i),
            );
        }
    }
    for (rule, status, at) in after_dialogs {
        if let Some(i) = at(tail, input) {
            return decide(status, (*rule).into(), Some(i));
        }
    }
    decide("idle", "idle: no rule matched".into(), None)
}
/// Non-empty screen rows: (row number, raw text, plain lower-cased text); see `activity_reason`.
type Rows<'a> = [(usize, &'a str, String)];
/// A cue: its rule name, the status it means, and how it finds its row among the last rows, given
/// the input row.
type Cue = (
    &'static str,
    &'static str,
    fn(&Rows, Option<usize>) -> Option<usize>,
);
/// Each harness's cues, each read at its own place on the screen, so text one agent quotes from
/// another changes nothing. The first list is read before the dialog checks, the second after them
/// (a dialog over OpenCode's footer or Claude's dim prompt still waits for a person). The pane
/// title, dialogs and menus are shared; a harness without rules gets the shared fallback.
fn cues(harness: &str) -> (&'static [Cue], &'static [Cue]) {
    const CODEX: &[Cue] = &[("codex status row", "working", codex_status)];
    const CLAUDE: (&[Cue], &[Cue]) = (
        &[
            ("spinner", "working", claude_spinner),
            ("footer \"esc to interrupt\"", "working", claude_footer),
        ],
        &[
            ("claude background agent wait", "working", claude_child_wait),
            ("dim prompt", "working", claude_dim_prompt),
        ],
    );
    const OPENCODE: &[Cue] = &[("opencode footer", "working", opencode_footer)];
    const QWEN: &[Cue] = &[
        ("qwen provider dialog", "blocked", qwen_provider_dialog),
        ("qwen status row", "working", qwen_status),
    ];
    const KIMI: &[Cue] = &[
        ("kimi dialog footer", "blocked", kimi_dialog),
        ("kimi moon spinner", "working", kimi_spinner),
    ];
    const HERMES: &[Cue] = &[
        (
            "hermes prompt icon: a question or approval",
            "blocked",
            hermes_asks,
        ),
        ("hermes prompt icon: agent running", "working", hermes_runs),
        ("hermes picker footer", "blocked", hermes_picker),
    ];
    const FALLBACK: &[Cue] = &[(
        "fallback: footer \"esc to interrupt\"",
        "working",
        any_footer,
    )];
    match harness {
        "codex" => (CODEX, &[]),
        "claude" => CLAUDE,
        "opencode" => (&[], OPENCODE),
        "hermes" => (
            HERMES,
            &[("hermes prompt row not on screen", "unknown", hermes_absent)],
        ),
        "qwen" => (QWEN, &[("qwen box not on screen", "unknown", qwen_absent)]),
        "kimi" => (KIMI, &[("kimi box not on screen", "unknown", kimi_absent)]),
        _ => (FALLBACK, &[]),
    }
}
/// The screen row right above tail[i], unless a blank row was between them.
fn row_above<'a>(tail: &Rows<'a>, i: usize) -> Option<&'a str> {
    (i > 0 && tail[i - 1].0 + 1 == tail[i].0).then(|| tail[i - 1].1)
}
/// The last row above `end` that starts in the first column and is no rule line: transcript
/// continuations, quotes and tips are indented under it.
fn last_block_row(tail: &Rows, end: usize) -> Option<usize> {
    (0..end).rev().find(|&i| {
        let p = plain(tail[i].1);
        !p.starts_with(char::is_whitespace) && !p.starts_with('─')
    })
}
/// Codex's status row "• Working (6s • esc to interrupt)": the screen row right over its input
/// box, no blank row between (an answer is set off from the box by one), in that shape: one
/// bullet, a header, then the elapsed time.
fn codex_status(tail: &Rows, input: Option<usize>) -> Option<usize> {
    let input = input?;
    row_above(tail, input)?;
    let i = input - 1;
    let (head, paren) = tail[i].2.rsplit_once(" (")?;
    (plain(tail[i].1).starts_with('•')
        && head.matches('•').count() == 1
        && paren.starts_with(|c: char| c.is_ascii_digit())
        && paren.ends_with("• esc to interrupt)"))
    .then_some(i)
}
/// Claude Code's spinner line ("✢ Vibing…"), the last block over its input box (or the screen's
/// end when no box is drawn).
fn claude_spinner(tail: &Rows, input: Option<usize>) -> Option<usize> {
    let i = last_block_row(tail, input.unwrap_or(tail.len()))?;
    let l = &tail[i].2;
    (l.starts_with(['✢', '✳', '✶', '✻', '✽', '*', '·']) && l.contains('…')).then_some(i)
}
/// Claude Code 2.1's footer under its input box: "⏵⏵ … · esc to interrupt".
fn claude_footer(tail: &Rows, input: Option<usize>) -> Option<usize> {
    (input? + 1..tail.len()).find(|&i| tail[i].2.contains("esc to interrupt"))
}
fn claude_child_wait(tail: &Rows, input: Option<usize>) -> Option<usize> {
    let i = last_block_row(tail, input?)?;
    // This replaces the elapsed-time row while native children keep working after parent Stop.
    let line = plain(tail[i].1).trim_end().to_lowercase();
    let (count, rest) = line.strip_prefix("✻ waiting for ")?.split_once(' ')?;
    (count.parse::<usize>().is_ok_and(|n| n > 0)
        && matches!(
            rest,
            "background agent to finish" | "background agents to finish"
        ))
    .then_some(i)
}
/// Claude Code's input prompt "❯", dimmed for the whole turn (default color when idle).
fn claude_dim_prompt(tail: &Rows, _: Option<usize>) -> Option<usize> {
    let i = (0..tail.len())
        .rev()
        .find(|&i| tail[i].2.starts_with('❯') && not_a_choice(row_above(tail, i), &tail[i].2))?;
    tail[i]
        .1
        .split('❯')
        .next()
        .is_some_and(|before| {
            before
                .rfind("\x1b[")
                .is_some_and(|j| !before[j..].starts_with("\x1b[39m"))
        })
        .then_some(i)
}
/// OpenCode's footer, under its input box's bottom border "╹▀▀▀" and in the last four rows:
/// "⬝⬝■■ esc interrupt … ctrl+p commands".
fn opencode_footer(tail: &Rows, _: Option<usize>) -> Option<usize> {
    let border = tail.iter().rposition(|(_, _, l)| l.starts_with('╹'))?;
    (tail.len().saturating_sub(4).max(border + 1)..tail.len()).find(|&i| {
        let l = &tail[i].2;
        l.contains("esc interrupt") && (l.contains(['⬝', '■']) || l.contains("ctrl+p commands"))
    })
}
/// Hermes's prompt row: the last row right under a rule line, with another rule as the next
/// non-empty row (a blanked draft leaves empty rows between) or at the screen's end.
/// In front of its "❯" Hermes draws an icon for its state (none when idle); a narrow terminal shows
/// the icon alone.
fn hermes_prompt(tail: &Rows) -> Option<(usize, char)> {
    let first = tail.first()?.0;
    let last = tail.last()?.0;
    let lines: Vec<_> = (first..=last)
        .map(|row| {
            tail.iter()
                .find(|(i, _, _)| *i == row)
                .map_or(String::new(), |(_, raw, _)| raw.to_string())
        })
        .collect();
    let index = |row| tail.iter().position(|(i, _, _)| *i == first + row);
    if let Some((row, working)) = hermes_modern_composer(&lines) {
        return Some((index(row)?, if working { '☤' } else { '❯' }));
    }
    let (row, _) = hermes_classic_composer(&lines)?;
    let i = index(row)?;
    let icon = tail[i].2.chars().next()?;
    Some((
        i,
        if "☤⚙?✎⚠🔐🔑".contains(icon) || ('\u{2801}'..='\u{28ff}').contains(&icon) {
            icon
        } else {
            '❯'
        },
    ))
}
pub(crate) fn hermes_classic_composer(raw: &[String]) -> Option<(usize, usize)> {
    let lines: Vec<_> = raw.iter().map(|l| plain(l)).collect();
    (1..lines.len()).rev().find_map(|start| {
        let top = lines[start - 1].trim();
        if !(top.starts_with("──")
            && top.contains("────────")
            && top.ends_with('─')
            && hermes_composer_text(&lines[start]).is_some())
        {
            return None;
        }
        // Classic modals retain the chat input underneath their selectable panel.
        // Only inspect the adjacent panel, so earlier printed panels remain history.
        if let Some(last) = lines[..start - 1]
            .iter()
            .rposition(|l| !l.trim().is_empty())
        {
            let first = lines[..=last]
                .iter()
                .rposition(|l| {
                    let l = l.trim();
                    !l.is_empty() && !l.starts_with(['╭', '│', '╰', '╔', '║', '╚', '┌', '└'])
                })
                .map_or(0, |i| i + 1);
            if lines[first..=last].iter().any(|l| {
                l.trim()
                    .strip_prefix(['│', '║'])
                    .is_some_and(|l| l.trim_start().starts_with(['❯', '▸', '>']))
            }) {
                return None;
            }
        }
        let end = (start + 1..lines.len()).find(|&i| {
            let l = lines[i].trim();
            !l.is_empty() && l.chars().all(|c| c == '─')
        })?;
        let mut after = lines[end + 1..].iter().filter(|l| !l.trim().is_empty());
        if let Some(footer) = after.next()
            && (!footer.trim().starts_with('☤') || after.next().is_some())
        {
            return None;
        }
        Some((start, end))
    })
}
/// A prompt prefix is separate from the editable text in the TUI's ANSI output. Plain
/// captures retain a symbol token, optionally after the profile or a state/branding icon.
pub(crate) fn hermes_composer_text(line: &str) -> Option<&str> {
    fn symbol(token: &str) -> bool {
        !token.is_empty()
            && !token.starts_with(['*', '•'])
            && token.chars().count() <= 8
            && token.chars().all(|c| {
                !c.is_ascii_alphanumeric() && c != '_' && !('\u{2500}'..='\u{257f}').contains(&c)
            })
            && !token.chars().all(|c| "*•─│║".contains(c))
    }
    let text = line.trim_start();
    if text.starts_with("\x1b[") && text.contains("\x1b[1m") {
        for (i, _) in text.match_indices("\x1b[") {
            let code = &text[i..];
            for reset in ["\x1b[0m", "\x1b[39m"] {
                if code.starts_with(reset) {
                    let prefix = plain(&text[..i]);
                    let prefix = prefix.trim();
                    if !prefix.is_empty()
                        && prefix.chars().count() <= 64
                        && !prefix.contains(['│', '║', '─'])
                        && prefix.split_whitespace().last().is_some_and(symbol)
                    {
                        return Some(&text[i + reset.len()..]);
                    }
                }
            }
        }
    }
    let unstyled = plain(line);
    let content = (|text: &str| -> Option<usize> {
        let (first, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        let rest = rest.trim_start();
        let (marker, after) = if symbol(first) {
            (first, rest)
        } else {
            if first.is_empty()
                || !first
                    .chars()
                    .all(|c| c.is_alphanumeric() || "_-".contains(c))
            {
                return None;
            }
            let (marker, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            if !symbol(marker) {
                return None;
            }
            (marker, after.trim_start())
        };
        if !symbol(marker) {
            return None;
        }
        // Branding/state may precede the actual marker (for example Ψ > or ☤ ❯).
        for suffix in ["❯", ">"] {
            if let Some(after) = after.strip_prefix(suffix)
                && (after.is_empty() || after.starts_with(char::is_whitespace))
            {
                return Some(unstyled.len() - after.trim_start().len());
            }
        }
        Some(unstyled.len() - after.len())
    })(unstyled.trim_start())?;
    let mut copied = 0;
    let mut end = 0;
    let mut chars = line.char_indices();
    while copied < content {
        let (i, c) = chars.next()?;
        if c == '\x1b' {
            if chars.next()?.1 != '[' {
                return None;
            }
            for (_, c) in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        } else {
            copied += c.len_utf8();
            end = i + c.len_utf8();
        }
    }
    Some(&line[end..])
}
/// The TUI's live status rule and adjacent, unobstructed composer. Overlays hide the
/// composer; a bottom status rule can instead follow it after a blank transcript boundary.
pub(crate) fn hermes_modern_composer(raw: &[String]) -> Option<(usize, bool)> {
    let lines: Vec<_> = raw.iter().map(|l| plain(l)).collect();
    let indent = |s: &str| s.len() - s.trim_start().len();
    let bars: Vec<_> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.trim_start().starts_with("─ ") && l.contains(" │ "))
        .collect();
    let margin = bars.iter().map(|(_, l)| indent(l)).min()?;
    let bar = bars.into_iter().rev().find(|(_, l)| indent(l) == margin)?.0;
    let ready = lines[bar].trim().to_lowercase().starts_with("─ ready │");
    let bottom = lines[bar + 1..].iter().all(|l| l.trim().is_empty());
    let row = if bottom {
        let row = (0..bar)
            .rev()
            .find(|&i| indent(&lines[i]) == margin && hermes_composer_text(&raw[i]).is_some())?;
        // Do not promote a transcript prompt above a modal panel to the live composer.
        if row == 0 || !lines[row - 1].trim().is_empty() {
            return None;
        }
        row
    } else {
        bar + 1
    };
    let text = plain(hermes_composer_text(raw.get(row)?)?);
    if indent(&lines[row]) != margin {
        return None;
    }
    let end = if bottom { bar } else { lines.len() };
    if lines[row + 1..end].iter().enumerate().any(|(i, l)| {
        indent(l) <= margin
            && l.trim_start().starts_with(['╭', '╔', '┌'])
            && lines[row + 2 + i..end]
                .iter()
                .any(|l| l.trim_start().starts_with(['╰', '╚', '└']))
    }) {
        return None;
    }
    let working = !ready
        && (text.trim().eq_ignore_ascii_case("Ctrl+C to interrupt…") || lines[bar].contains(" · "));
    (ready || working).then_some((row, working))
}

fn hermes_model_picker(lines: &[String]) -> Option<usize> {
    fn inner(line: &str) -> Option<&str> {
        line.trim()
            .strip_prefix('║')?
            .split('║')
            .next()
            .map(str::trim)
    }
    let footer = lines.iter().rposition(|line| {
        inner(line).is_some_and(|text| {
            text.eq_ignore_ascii_case(
                "↑/↓ select · Enter choose · ^d disconnect · Esc clear/back · q close",
            )
        })
    })?;
    if !lines.get(footer + 1)?.trim().starts_with("╚═")
        || lines[footer + 2..].iter().any(|l| !l.trim().is_empty())
    {
        return None;
    }
    let top = lines[..footer].iter().rposition(|line| {
        inner(line).is_some_and(|text| text.eq_ignore_ascii_case("Select provider (step 1/3)"))
    })?;
    lines[top + 1..footer]
        .iter()
        .any(|line| {
            inner(line).is_some_and(|text| {
                text.strip_prefix("▸ ")
                    .and_then(|t| t.split_once(". "))
                    .is_some_and(|(n, _)| n.parse::<usize>().is_ok())
            })
        })
        .then_some(footer)
}

/// Remote input needs positive proof. Labels and language never grant access to a form.
pub(crate) fn hermes_secret_prompt(screen: &str) -> bool {
    if screen_dialog(screen).is_some() {
        return false;
    }
    let raw: Vec<_> = screen.lines().map(str::to_string).collect();
    if hermes_modern_composer(&raw).is_some() {
        return false;
    }
    let lines: Vec<_> = raw.iter().map(|l| plain(l)).collect();
    if hermes_model_picker(&lines).is_some() {
        return false;
    }
    if let Some((start, end)) = hermes_classic_composer(&lines) {
        let prompt = lines[start].trim_start();
        let icon = prompt.split_once('❯').map_or("", |(icon, _)| icon);
        let masked = lines[start..end].iter().any(|l| {
            hermes_composer_text(l).is_some_and(|text| text.trim_start().starts_with(['*', '•']))
        });
        return masked || icon.contains(['?', '✎', '⚠', '🔐', '🔑', '🔢', '⚙']);
    }
    true
}

// Credential cues only decorate a refused frame's status; they never permit input.
fn hermes_credential_frame(screen: &str) -> bool {
    let lines: Vec<_> = screen
        .lines()
        .map(|l| plain(l).trim().to_string())
        .collect();
    if hermes_question_dialog(screen)
        .or_else(|| hermes_approval_dialog(screen))
        .is_some()
    {
        return false;
    }
    let before = hermes_classic_composer(&lines).map_or(0, |(start, _)| start.saturating_sub(1));
    let boundary = (1..before)
        .rev()
        .find(|&i| {
            lines[i].starts_with('☤')
                && lines[..i]
                    .iter()
                    .rev()
                    .find(|l| !l.is_empty())
                    .is_some_and(|l| l.chars().all(|c| c == '─'))
        })
        .map_or(0, |i| i + 1);
    let form = &lines[boundary..];
    // Form navigation and masked input are computer-only even when field names are neutral.
    if form.windows(2).any(|rows| {
        rows[0].starts_with('─') && (rows[1].starts_with("**") || rows[1].starts_with("••"))
    }) || form.iter().any(|l| {
        (!l.is_empty() && l.chars().all(|c| "*•".contains(c)))
            || (l.starts_with("****") && l.contains("Type /"))
            || (l.contains("type the value") && l.contains("Enter for next field"))
            || (l.contains("↑/↓")
                && l.contains("Tab")
                && l.contains("←/→")
                && l.contains("Enter")
                && l.contains("Esc"))
    }) {
        return true;
    }
    if let Some(footer) = lines
        .iter()
        .rposition(|l| l.to_lowercase() == "↑↓ navigate  enter/space select  esc cancel")
    {
        let choices: Vec<_> = lines[footer + 1..]
            .iter()
            .filter(|l| !l.is_empty())
            .collect();
        if choices.len() >= 2
            && choices
                .iter()
                .all(|l| l.contains("(○)") || l.contains("(●)"))
            && choices.iter().filter(|l| l.contains("(●)")).count() == 1
        {
            return false;
        }
    }
    if hermes_model_picker(&lines).is_some() {
        return false;
    }
    let credential = |text: &str| {
        text.contains(['🔐', '🔑', '🔢'])
            || text
                .to_lowercase()
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|word| {
                    matches!(
                        word,
                        "password" | "passphrase" | "token" | "key" | "code" | "vault" | "secret"
                    )
                })
    };
    if let Some((start, end)) = hermes_classic_composer(&lines) {
        let icon = lines[start]
            .split_once('❯')
            .map_or("", |(icon, _)| icon.trim());
        if icon.is_empty()
            || icon
                .chars()
                .all(|c| "☤⚙".contains(c) || ('\u{2801}'..='\u{28ff}').contains(&c))
        {
            return false;
        }
        return lines[start..end].iter().any(|l| credential(l));
    }
    if hermes_modern_composer(&screen.lines().map(str::to_string).collect::<Vec<_>>()).is_some() {
        return false;
    }
    // Without a proven idle/working composer the frame is blocked or unknown. A credential
    // anywhere in that region wins over keypad access, including wrapped or unbounded panels.
    lines.iter().any(|l| credential(l))
}

/// Qwen Code's status row "⠏ Thinking… (12s · esc to cancel)", right over its input box's top rule.
fn qwen_status(tail: &Rows, _: Option<usize>) -> Option<usize> {
    (0..tail.len().saturating_sub(1)).rev().find(|&i| {
        tail[i].2.ends_with("esc to cancel)")
            && tail[i + 1].0 == tail[i].0 + 1
            && tail[i + 1].2.chars().all(|c| c == '─')
    })
}
/// No Qwen Code box on screen (its "> " row in the first column right under a rule): another
/// program named qwen, or Qwen before it draws one.
fn qwen_absent(tail: &Rows, _: Option<usize>) -> Option<usize> {
    let rule = |l: &str| !l.is_empty() && l.chars().all(|c| c == '─');
    let boxed = (1..tail.len()).any(|i| {
        plain(tail[i].1).starts_with('>')
            && row_above(tail, i).is_some_and(|l| rule(plain(l).trim()))
    });
    (!boxed).then(|| tail.len().checked_sub(1)).flatten()
}
/// Qwen Code's first-run "Connect a Provider" dialog, read by its last choice (its title sits above
/// the last rows).
fn qwen_provider_dialog(tail: &Rows, _: Option<usize>) -> Option<usize> {
    tail.iter().position(|(_, _, l)| {
        l.trim_start_matches(['│', ' '])
            .starts_with("manually connect a local server")
    })
}
/// Kimi Code's dialog footers: approvals "↑/↓ select · 1/2/3/4 choose · ↵ confirm", the trust
/// dialog "↑↓ navigate · Enter select · Esc exit".
fn kimi_dialog(tail: &Rows, input: Option<usize>) -> Option<usize> {
    if input.is_some() {
        return None;
    }
    tail.iter().position(|(_, _, l)| {
        l.contains("↵ confirm") || (l.contains("navigate") && l.contains("enter select"))
    })
}
/// Kimi Code's turn spinner at the start of a row: a moon phase ("🌒 · Tip: …") or a braille frame
/// ("⠙ Working… · Tip: …").
fn kimi_spinner(tail: &Rows, _: Option<usize>) -> Option<usize> {
    tail.iter().position(|(_, _, l)| {
        l.chars().next().is_some_and(|c| {
            let moon = ('\u{1f311}'..='\u{1f318}').contains(&c);
            let braille = ('\u{2801}'..='\u{28ff}').contains(&c);
            let rest = l[c.len_utf8()..].trim_start();
            (moon || braille)
                && (rest.is_empty()
                    || rest.starts_with("· tip:")
                    || (braille && rest.starts_with("working")))
        })
    })
}
fn kimi_absent(tail: &Rows, input: Option<usize>) -> Option<usize> {
    input.is_none().then(|| tail.len().checked_sub(1)).flatten()
}
/// Whether text submitted while the harness works may stop the running turn: Hermes's default
/// `busy_input_mode` interrupts, and its screen never says which mode is set (the busy hint is one
/// localized string for all of them).
fn interrupts_turn(harness: &str) -> bool {
    harness == "hermes"
}
/// No Hermes prompt row on screen (another program named hermes, or Hermes before it draws one):
/// nothing on it says what Hermes is doing.
fn hermes_absent(tail: &Rows, _: Option<usize>) -> Option<usize> {
    hermes_prompt(tail)
        .is_none()
        .then(|| tail.len().checked_sub(1))
        .flatten()
}
/// Hermes waits for a person: a clarify question (?, ✎ typing an answer), an approval or confirm
/// (⚠), a sudo password or a secret (🔐, 🔑).
fn hermes_asks(tail: &Rows, _: Option<usize>) -> Option<usize> {
    hermes_prompt(tail)
        .filter(|(_, icon)| "?✎⚠🔐🔑".contains(*icon))
        .map(|(i, _)| i)
}
/// Hermes runs a turn (☤), connects (⚙), or runs a slow command (a braille spinner frame).
fn hermes_runs(tail: &Rows, _: Option<usize>) -> Option<usize> {
    hermes_prompt(tail)
        .filter(|(_, icon)| "☤⚙".contains(*icon) || ('\u{2801}'..='\u{28ff}').contains(icon))
        .map(|(i, _)| i)
        .or_else(|| {
            let i = tail.len().checked_sub(1)?;
            let line = &tail[i].2;
            (line.starts_with('☤')
                && line.contains("msg=interrupt")
                && line.contains("ctrl+c cancel")
                && row_above(tail, i).is_some_and(|l| {
                    let l = plain(l);
                    !l.trim().is_empty() && l.trim().chars().all(|c| c == '─')
                }))
            .then_some(i)
        })
}
/// Hermes's setup and model pickers, with no prompt row: "↑↓ navigate  ENTER/SPACE select  ESC
/// cancel".
fn hermes_picker(tail: &Rows, _: Option<usize>) -> Option<usize> {
    tail.iter().position(|(_, _, l)| {
        l.contains("navigate") && l.contains("select") && l.contains("esc cancel")
    })
}
/// A harness pctl has no rules for: "esc to interrupt" anywhere in the last rows.
fn any_footer(tail: &Rows, _: Option<usize>) -> Option<usize> {
    tail.iter()
        .position(|(_, _, l)| l.contains("esc to interrupt"))
}
/// Codex before its first turn and still starting: Some(the row that says so), or Some(None)
/// for the title alone. `rows` are the screen's non-empty rows, lower-cased (see `activity_reason`).
fn codex_starting(rows: &[(usize, &str, String)], spinner: bool) -> Option<Option<usize>> {
    let input = rows
        .iter()
        .rposition(|(_, _, l)| l.starts_with(['›', '❯', '»']) && !menu_row(l))?;
    let welcome = rows[..input]
        .iter()
        .position(|(_, _, l)| l.starts_with("to get started, describe a task"))?;
    let transcript = |l: &str| l.starts_with(['•', '›', '❯', '»']);
    if rows[..welcome].iter().any(|(_, _, l)| transcript(l)) {
        return None;
    }
    let status = (input > welcome + 1 && rows[input - 1].2.starts_with("• starting mcp servers"))
        .then_some(input - 1);
    let commands = welcome + 1..status.unwrap_or(input);
    if !rows[commands].iter().all(|(_, _, l)| l.starts_with('/')) {
        return None;
    }
    let footer = (input + 1..rows.len()).find(|&i| rows[i].2.contains("tab to queue message"));
    match status.or(footer) {
        Some(i) => Some(Some(i)),
        None => spinner.then_some(None),
    }
}
/// A numbered choice under the cursor ("› 1. Update now", "❯ 2. No") waits for a person: Codex
/// update and trust menus carry none of the question words, and Enter would pick the choice.
pub(crate) fn menu_row(l: &str) -> bool {
    l.strip_prefix(['›', '❯', '»']).is_some_and(|r| {
        let r = r.trim_start();
        let digits = r.len() - r.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        digits > 0 && r[digits..].starts_with('.')
    })
}
/// A numbered dialog waiting for a person, as the screen shows it: its rows (the cursor dropped,
/// so moving it is the same dialog) and each choice's digit and words. `inputs` is the run's
/// opaque answer revision when it was read (input plus observed appearance revisions).
#[derive(Debug, PartialEq, serde::Serialize)]
pub(crate) struct Dialog {
    pub(crate) text: String,
    pub(crate) choices: Vec<Choice>,
    pub(crate) inputs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) active_tab: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) confirm_key: Option<String>,
}
#[derive(Debug, PartialEq, serde::Serialize)]
pub(crate) struct Choice {
    pub(crate) key: String,
    pub(crate) label: String,
    #[serde(skip)]
    pub(crate) keys: Vec<String>,
}
/// The run and answer revision shown by the page. `text` binds either a recognized dialog or,
/// with `screen`, the exact visible capture used for one terminal key while waiting.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
pub struct Shown {
    pub run: String,
    pub inputs: u64,
    pub text: String,
    #[serde(default)]
    pub screen: bool,
}
#[derive(Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct AnswerAppearance {
    revision: u64,
    waiting: Option<bool>,
    frame: Option<String>,
}
#[derive(Debug)]
pub(crate) struct AnswerCaptureChanged;
impl std::fmt::Display for AnswerCaptureChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "stale_dialog: the dialog appearance changed during capture; refresh before answering",
        )
    }
}
impl std::error::Error for AnswerCaptureChanged {}
impl AnswerAppearance {
    fn observe(&mut self, waiting: bool, capture: Option<(&str, u64)>) -> Result<()> {
        let frame = if let Some((frame, revision)) = capture {
            if !waiting || revision != self.revision {
                bail!(AnswerCaptureChanged);
            }
            Some(frame)
        } else {
            None
        };
        let changed = self.waiting.is_some_and(|old| old != waiting)
            || (waiting
                && frame
                    .zip(self.frame.as_deref())
                    .is_some_and(|(a, b)| a != b));
        if changed {
            self.revision = self
                .revision
                .checked_add(1)
                .context("answer revision exhausted")?;
        }
        self.waiting = Some(waiting);
        if !waiting {
            self.frame = None;
        } else if let Some(frame) = frame {
            self.frame = Some(frame.into());
        }
        Ok(())
    }
    fn read(path: &Path) -> Result<Self> {
        match fs::metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
            Ok(metadata) => ensure!(
                metadata.len() <= 4096,
                "answer observation capacity exceeded"
            ),
        }
        match fs::read(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
            Ok(data) => {
                ensure!(data.len() <= 4096, "answer observation capacity exceeded");
                Ok(serde_json::from_slice(&data)?)
            }
        }
    }
}
fn answer_appearance_text(dialog: &Dialog) -> String {
    if !dialog.text.starts_with("⚠ approval required · ")
        && !dialog.text.starts_with("ask 1 question\n")
    {
        return dialog.text.clone();
    }
    let mut lines: Vec<_> = dialog.text.lines().map(str::to_owned).collect();
    if let Some(footer) = lines.iter().position(|l| {
        let l = l.trim().trim_matches('║').trim();
        l.starts_with("↑/↓ select · Enter confirm") || l.starts_with("0/1 answered · ")
    }) {
        for i in (0..footer).rev() {
            let row = lines[i].trim().trim_matches('║').trim();
            let row = row.strip_prefix("▸ ").unwrap_or(row);
            let Some((key, label)) = row.split_once(". ") else {
                break;
            };
            let Ok(number) = key.parse::<usize>() else {
                break;
            };
            if !(1..=6).contains(&number) {
                break;
            }
            lines[i] = format!("{key}. {label}");
            if number == 1 {
                break;
            }
        }
    }
    lines.join("\n")
}
pub(crate) fn answer_identity(raw: &str, dialog: Option<&Dialog>, whole: bool) -> Result<String> {
    use sha2::{Digest, Sha256};
    let bytes = match dialog.filter(|_| whole) {
        Some(dialog) => serde_json::to_vec(&(
            answer_appearance_text(dialog),
            dialog
                .choices
                .iter()
                .map(|c| (&c.key, &c.label))
                .collect::<Vec<_>>(),
            &dialog.prompt,
            &dialog.active_tab,
            &dialog.confirm_key,
        ))?,
        None => raw.as_bytes().to_vec(),
    };
    Ok(format!(
        "{}:{:x}",
        if whole { "dialog" } else { "raw" },
        Sha256::digest(bytes)
    ))
}
impl Core {
    fn answer_appearance_path(&self, run: &str) -> PathBuf {
        use sha2::{Digest, Sha256};
        self.state
            .join("answer-appearances")
            .join(format!("{:x}.json", Sha256::digest(run.as_bytes())))
    }
    /// Existing owner reads end an appearance; unchanged reads never rewrite its record.
    pub(crate) fn observe_answer(&self, view: &Value, capture: Option<(&str, u64)>) -> Result<u64> {
        use std::os::unix::fs::OpenOptionsExt;
        let Some(run) = view["run_id"].as_str() else {
            return Ok(0);
        };
        let waiting = match view["status"].as_str() {
            Some("blocked") => Some(true),
            Some("working" | "idle" | "exited" | "stopped") => Some(false),
            _ => None,
        };
        let path = self.answer_appearance_path(run);
        if waiting != Some(true) && !path.exists() {
            return Ok(0);
        }
        fs::create_dir_all(path.parent().context("answer observation directory")?)?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(path.with_extension("lock"))?;
        ensure!(
            crate::lock_within(&lock, Duration::from_secs(5))?,
            "answer observation busy"
        );
        if matches!(view["status"].as_str(), Some("exited" | "stopped")) {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            return Ok(0);
        }
        let mut next = match AnswerAppearance::read(&path) {
            Ok(record) => record,
            Err(_) => {
                // Damage ends old presses. Keep the new opaque revision exact in browser JSON.
                let record = AnswerAppearance {
                    revision: ((Uuid::new_v4().as_u128() as u64) & ((1_u64 << 48) - 1)).max(1),
                    ..AnswerAppearance::default()
                };
                crate::atomic_json(&path, &record)?;
                record
            }
        };
        let before = next.clone();
        if let Some(waiting) = waiting {
            next.observe(waiting, capture)?;
        }
        if next != before {
            crate::atomic_json(&path, &next)?;
        }
        Ok(next.revision)
    }
    fn answer_revision(&self, agent: &str, run: &str) -> Result<u64> {
        self.input_epoch(agent, run)?
            .checked_add(self.answer_appearance_revision(run)?)
            .context("answer revision exhausted")
    }
    pub(crate) fn answer_appearance_revision(&self, run: &str) -> Result<u64> {
        self.observe_answer(&json!({"run_id":run, "status":"unknown"}), None)
    }
}
fn same_answer_frame(before: &str, after: &str, columns: usize) -> bool {
    match (screen_dialog(before), screen_dialog(after)) {
        (Some(a), Some(b))
            if dialog_is_whole(before, &a, columns) && dialog_is_whole(after, &b, columns) =>
        {
            a == b
        }
        _ => before == after,
    }
}
pub(crate) fn partial_claude_permission(screen: &str) -> bool {
    let lines: Vec<_> = screen.lines().map(plain).collect();
    let Some(footer) = lines
        .iter()
        .rposition(|l| l.trim() == "Esc to cancel · Tab to amend")
    else {
        return false;
    };
    lines
        .iter()
        .find(|l| !l.trim().is_empty())
        .is_some_and(|l| l.trim_start().starts_with('│'))
        && !lines.iter().any(|l| l.trim() == "Bash command")
        && lines[..footer]
            .iter()
            .any(|l| l.trim() == "Do you want to proceed?")
        && lines[footer + 1..]
            .iter()
            .all(|l| l.trim().is_empty() || l.trim_start().starts_with('─'))
}
pub(crate) fn dialog_is_whole(screen: &str, dialog: &Dialog, columns: usize) -> bool {
    if dialog.text.starts_with("⚠ approval required · ")
        || dialog.text.starts_with("ask 1 question\n")
    {
        return columns > 0 && hermes_dialog_is_whole(screen, dialog, columns);
    }
    use unicode_width::UnicodeWidthStr;
    if columns == 0 || dialog.text.contains(['…', '↑', '↓']) || dialog.text.contains("...") {
        return false;
    }
    let lines: Vec<_> = screen.lines().map(plain).collect();
    fn inner(line: &str) -> &str {
        line.trim_matches(|c: char| c.is_whitespace() || matches!(c, '│' | '┃'))
    }
    let Some(first) = dialog.text.lines().next() else {
        return false;
    };
    if !matches!(
        first,
        "△ Permission required"
            | "Bash command"
            | "Edit file"
            | "Would you like to run the following command?"
            | "Accessing workspace:"
            | "Questions"
    ) && !(first.starts_with(['←', '☐', '☒'])
        && (dialog.active_tab.is_some()
            || matches!(
                live_question_footer(&lines),
                Some((_, QuestionKind::Claude))
            )))
        && !codex_question_header(first)
    {
        return false;
    }
    let mut headers = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| inner(line) == first);
    let Some((top, _)) = headers.next() else {
        return false;
    };
    if headers.next().is_some() {
        return false;
    }
    let review = first.starts_with('←')
        && dialog
            .choices
            .iter()
            .map(|c| c.label.as_str())
            .eq(["Submit answers", "Cancel"])
        && dialog.text.contains("Ready to submit your answers?");
    let Some(end) = review.then_some(lines.len()).or_else(|| {
        live_question_footer(&lines)
            .map(|(i, _)| i)
            .filter(|&i| i > top)
            .or_else(|| {
                (top + 1..lines.len()).rfind(|&i| {
                    let line = inner(&lines[i]);
                    question_footer(line).is_some()
                        || line.starts_with("Esc to cancel")
                        || line == "Press enter to confirm or esc to cancel"
                        || line == "Enter to confirm · Esc to cancel"
                        || line.contains("Allow once") && line.contains("enter confirm")
                })
            })
    }) else {
        return false;
    };
    if matches!(first, "Bash command" | "Edit file") {
        let body = lines[top..end]
            .iter()
            .map(|line| inner(line))
            .collect::<Vec<_>>()
            .join(" ");
        if body.contains("cannot be shown in full") || body.contains("too large to show") {
            return false;
        }
    }
    if first == "Bash command" {
        let rules: Vec<_> = (top..end)
            .filter(|&i| {
                let line = lines[i].trim();
                line.chars().count() >= 4 && line.chars().all(|c| c == '╌')
            })
            .collect();
        if !rules.is_empty() {
            return rules.len() == 2
                && rules[1] > rules[0] + 1
                && lines[top..end].iter().all(|line| {
                    let text = inner(line);
                    !text.to_lowercase().contains("truncated")
                        && !text.to_lowercase().contains("scroll")
                        && UnicodeWidthStr::width(line.trim_end()) <= columns
                });
        }
    }
    if first == "△ Permission required" {
        let body: Vec<_> = lines[top..end].iter().map(|line| inner(line)).collect();
        let one_command =
            matches!(body.as_slice(), [_, "", command, "", ""] if command.starts_with("$ "));
        let one_pattern = matches!(body.as_slice(), [_, "", "This will always allow the following patterns for this project.", "", pattern, "", ""] if pattern.starts_with("- "));
        if !one_command && !one_pattern {
            return false;
        }
    }
    let inset = if first == "△ Permission required" {
        5
    } else {
        2
    };
    lines[top..end].iter().all(|line| {
        let text = inner(line);
        text.is_empty()
            || text
                .chars()
                .all(|c| matches!(c, '─' | '╌' | '═' | '│' | '┃' | '╭' | '╰' | ' '))
            || (!text.to_lowercase().contains("truncated")
                && !text.to_lowercase().contains("scroll")
                && UnicodeWidthStr::width(line.trim_end()) < columns.saturating_sub(inset))
    })
}
/// The live dialog and the keys its controls use. Buttons require a proven plain-choice shape;
/// question frames additionally prove their reserved entry rows, tabs and controls.
/// An incomplete or ambiguous frame returns None for the guarded keypad fallback.
pub(crate) fn screen_dialog(screen: &str) -> Option<Dialog> {
    if let Some(dialog) = hermes_answer_dialog(screen)
        .or_else(|| trust_dialog(screen))
        .or_else(|| permission_dialog(screen))
    {
        return Some(dialog);
    }
    let lines: Vec<_> = screen.lines().map(plain).collect();
    if live_question_footer(&lines).is_some() {
        return question_dialog(screen);
    }
    if let Some(dialog) = question_dialog(screen) {
        return Some(dialog);
    }
    let menu = activity_reason("", screen, "");
    let cursor = menu.row.filter(|_| menu.rule == "numbered menu")? - 1;
    let lines: Vec<String> = screen.lines().map(plain).collect();
    let inner = |l: &str| {
        l.trim_matches(|c: char| c.is_whitespace() || c == '│')
            .to_string()
    };
    let choice = |l: &str| {
        let r = inner(l);
        let r = r.trim_start_matches(['›', '❯', '»']).trim_start();
        let digits = r.len() - r.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        (digits > 0 && r[digits..].starts_with(". "))
            .then(|| (r[..digits].to_string(), r[digits + 2..].trim().to_string()))
    };
    let mut first = cursor;
    while first > 0 && choice(&lines[first - 1]).is_some() {
        first -= 1;
    }
    let mut last = cursor;
    while last + 1 < lines.len() && choice(&lines[last + 1]).is_some() {
        last += 1;
    }
    let footer = |l: &str| {
        let t = l.trim().to_lowercase();
        t.is_empty() || t.starts_with(['╰', '─']) || t.contains("esc") || t.contains("enter")
    };
    if !lines[last + 1..].iter().all(|l| footer(l)) {
        return None;
    }
    let frame = (0..first)
        .rev()
        .find(|&i| lines[i].starts_with(['╭', '─', '╰', '⏺', '•', '>']))?;
    // Under a transcript mark (Codex has no rule) the agent's message, the command and the reason
    // are all indented like the approval's title: it starts there only when it is the one row
    // that reads like a title; a look-alike anywhere makes it ambiguous, so nothing is offered.
    let title = |l: &str| {
        let t = inner(l).to_lowercase();
        t.starts_with("would you like to") || t.starts_with("do you want to")
    };
    let top = if lines[frame].starts_with(['⏺', '•', '>']) {
        let mut titles = (frame + 1..first).filter(|&i| title(&lines[i]));
        match (titles.next(), titles.next()) {
            (Some(i), None) => i,
            _ => return None,
        }
    } else {
        frame + 1
    };
    let choices: Vec<(String, String)> = lines[first..=last]
        .iter()
        .filter_map(|l| choice(l))
        .collect();
    if choices.iter().any(|(key, _)| key.len() > 1) {
        return None;
    }
    let head: Vec<_> = lines[top..first]
        .iter()
        .map(|l| inner(l))
        .filter(|r| !r.is_empty())
        .collect();
    let labels: Vec<_> = choices.iter().map(|(_, label)| label.as_str()).collect();
    let controls: Vec<_> = lines[last + 1..]
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with(['─', '╰']))
        .collect();
    let column = |i: usize| {
        let (key, _) = choice(&lines[i])?;
        let n = lines[i].find(&format!("{key}. "))?;
        Some(lines[i][..n].chars().count())
    };
    if choices
        .iter()
        .enumerate()
        .any(|(i, (key, _))| key.parse::<usize>().ok() != Some(i + 1))
        || (first..=last).any(|i| column(i) != column(cursor))
        || lines[first..=last]
            .iter()
            .filter(|l| inner(l).starts_with(['❯', '›', '»']))
            .count()
            != 1
    {
        return None;
    }
    let claude_header = match head.first().map(String::as_str) {
        Some("Bash command") => head.last().is_some_and(|l| l == "Do you want to proceed?"),
        Some("Edit file") => head.last().is_some_and(|l| {
            l.starts_with("Do you want to make this edit to ") && l.ends_with('?')
        }),
        _ => false,
    };
    const BASH_PLAIN_ROWS: [usize; 2] = [0, 3];
    let claude_profile = match labels.as_slice() {
        ["Yes", "No"] | ["No", "Yes"] | ["No", "Yes, run it"] => {
            Some(("Esc to cancel · Tab to amend", false))
        }
        ["Yes", mode, "No"]
            if head.first().is_some_and(|l| l == "Edit file")
                && *mode
                    == "Yes, and switch to accept edits (auto-approve file edits and common file commands) for this session (shift+tab)" =>
        {
            Some((
                if cursor - first == 1 {
                    "Esc to cancel"
                } else {
                    "Esc to cancel · Tab to amend"
                },
                false,
            ))
        }
        [
            "Yes",
            prefix,
            "Yes, and switch to auto mode · auto mode handles these prompts for you",
            "No",
        ] if head.first().is_some_and(|l| l == "Bash command")
            && prefix
                .strip_prefix("Yes, and don’t ask again for: ")
                .is_some_and(|value| !value.trim().is_empty())
            && BASH_PLAIN_ROWS.contains(&(cursor - first)) =>
        {
            Some(("Esc to cancel · Tab to amend", true))
        }
        _ => None,
    };
    let claude_plain = inner(&lines[cursor]).starts_with('❯')
        && claude_header
        && claude_profile.is_some_and(|(control, _)| controls.as_slice() == [control]);
    let codex_plain = inner(&lines[cursor]).starts_with('›')
        && head
            .first()
            .is_some_and(|l| l == "Would you like to run the following command?")
        && controls.as_slice() == ["Press enter to confirm or esc to cancel"]
        && (labels.as_slice()
            == [
                "Yes, proceed (y)",
                "No, and tell Codex what to do differently (esc)",
            ]
            || (labels.len() == 3
                && labels[0] == "Yes, proceed (y)"
                && labels[2] == "No, and tell Codex what to do differently (esc)"
                && labels[1]
                    .strip_prefix("Yes, and don't ask again for commands that start with `")
                    .and_then(|l| l.strip_suffix("` (p)"))
                    .is_some_and(|l| !l.is_empty())));
    if !claude_plain && !codex_plain {
        return None;
    }
    let prompt = if claude_plain {
        Some(
            lines[top..first]
                .iter()
                .map(|l| {
                    if let Some((padding, body)) = l.split_once("│ ")
                        && padding.trim().is_empty()
                    {
                        body.trim_end().to_owned()
                    } else {
                        inner(l)
                    }
                })
                .collect::<Vec<_>>()
                .join("\n"),
        )
    } else if codex_plain {
        let command = (top..first).find(|&i| inner(&lines[i]).starts_with("$ "))?;
        let indent: String = lines[top]
            .chars()
            .take_while(|c| c.is_whitespace())
            .collect();
        let mut body: Vec<_> = lines[command..first]
            .iter()
            .map(|l| l.strip_prefix(&indent).unwrap_or(l).trim_end().to_owned())
            .collect();
        while body.last().is_some_and(String::is_empty) {
            body.pop();
        }
        let display = lines[top..command]
            .iter()
            .map(|l| inner(l))
            .filter(|l| !l.is_empty())
            .chain(body)
            .collect::<Vec<_>>()
            .join("\n");
        Some(display)
    } else {
        None
    };
    let mixed_bash = claude_plain && claude_profile.is_some_and(|(_, mixed_bash)| mixed_bash);
    let guard_head = if codex_plain || claude_plain {
        // Keep the title canonical for frame recognition; body indentation, blank rows and
        // trailing cells belong to the guard even when the human prompt omits UI padding.
        std::iter::once(inner(&lines[top]))
            .chain(lines[top + 1..first].iter().cloned())
            .collect()
    } else {
        head
    };
    let text = guard_head
        .into_iter()
        .chain(choices.iter().map(|(k, l)| format!("{k}. {l}")))
        .collect::<Vec<_>>()
        .join("\n");
    Some(Dialog {
        text,
        choices: choices
            .into_iter()
            .enumerate()
            .filter(|(i, _)| !mixed_bash || BASH_PLAIN_ROWS.contains(i))
            .map(|(i, (key, label))| {
                let keys = if mixed_bash {
                    let selected = cursor - first;
                    let direction = if i < selected { "Up" } else { "Down" };
                    let mut keys = vec![direction.to_owned(); i.abs_diff(selected)];
                    keys.push("Enter".into());
                    keys
                } else {
                    vec![key.clone()]
                };
                Choice { keys, key, label }
            })
            .collect(),
        inputs: 0,
        prompt,
        active_tab: None,
        confirm_key: None,
    })
}

fn hermes_approval_heading(line: &str) -> String {
    let line = line.trim().trim_matches('║').trim();
    line.split_once("  ")
        .map_or(line, |(heading, _)| heading)
        .trim_end()
        .to_owned()
}
fn hermes_dialog_span(screen: &str, dialog: &Dialog) -> Option<std::ops::Range<usize>> {
    let first = dialog.text.lines().next()?;
    let boxed = first.starts_with("⚠ approval required · ");
    if boxed {
        hermes_approval_dialog(screen)?;
    } else if first == "ask 1 question" {
        hermes_question_dialog(screen)?;
    } else {
        return None;
    }
    let lines: Vec<_> = screen.lines().map(hermes_dialog_line).collect();
    let mut headings = lines.iter().enumerate().filter(|(_, l)| {
        if boxed {
            hermes_approval_heading(l) == hermes_approval_heading(first)
        } else {
            l.as_str() == first
        }
    });
    let (start, _) = headings.next()?;
    if headings.next().is_some() {
        return None;
    }
    let end = if boxed {
        lines
            .iter()
            .rposition(|l| l.starts_with('╚') && l.ends_with('╝'))?
    } else {
        let bar = lines
            .iter()
            .rposition(|l| l.starts_with("─ ") && l.contains(" │ "))?;
        lines[..bar].iter().rposition(|l| !l.is_empty())? + 1
    };
    (end > start).then_some(start..end)
}
fn hermes_dialog_is_whole(screen: &str, dialog: &Dialog, columns: usize) -> bool {
    use unicode_width::UnicodeWidthStr;
    let Some(span) = hermes_dialog_span(screen, dialog) else {
        return false;
    };
    let raw: Vec<_> = screen.lines().map(plain).collect();
    let lines: Vec<_> = screen.lines().map(hermes_dialog_line).collect();
    let cropped = |s: &str| {
        s.contains(['…', '↑', '↓'])
            || s.contains("...")
            || s.to_lowercase().contains("truncated")
            || s.to_lowercase().contains("scroll")
            || (s.trim().starts_with("lines ") && s.contains(" of "))
    };
    if dialog.text.starts_with("⚠ approval required · ") {
        let inner = |i: usize| lines[i].strip_prefix('║')?.strip_suffix('║');
        let Some(first_choice) = span.clone().find(|&i| {
            inner(i).is_some_and(|l| {
                let l = l.trim();
                l.starts_with("▸ 1. ") || l.starts_with("1. ")
            })
        }) else {
            return false;
        };
        // The complete box and native controls bound every physical wrapped command row.
        if first_choice < span.start + 2 {
            return false;
        }
        span.clone().all(|i| {
            let bounded = inner(i).is_some();
            let complete = i >= first_choice
                || if i == span.start {
                    !cropped(&hermes_approval_heading(inner(i).unwrap_or_default()))
                } else {
                    !cropped(inner(i).unwrap_or_default())
                };
            bounded
                && (i == span.start || UnicodeWidthStr::width(lines[i].as_str()) <= columns)
                && complete
        })
    } else {
        let Some(footer) = span
            .clone()
            .find(|&i| lines[i].starts_with("0/1 answered · "))
        else {
            return false;
        };
        // The parser proves the complete wrapped footer separately; its arrows are controls.
        (span.start..footer).all(|i| {
            let indent = raw[i].len() - raw[i].trim_start().len();
            !cropped(&lines[i])
                && UnicodeWidthStr::width(lines[i].as_str()) + indent < columns.saturating_sub(2)
        })
    }
}
fn hermes_answer_dialog(screen: &str) -> Option<Dialog> {
    let mut dialog = hermes_approval_dialog(screen).or_else(|| hermes_question_dialog(screen))?;
    if let Some(span) = hermes_dialog_span(screen, &dialog) {
        let first = hermes_approval_heading(dialog.text.lines().next()?);
        let raw: Vec<_> = screen.lines().map(plain).collect();
        if first.starts_with("⚠ approval required · ") {
            let command: Vec<_> = raw[span.start + 1..span.end]
                .iter()
                .map(|l| {
                    let l = hermes_dialog_line(l);
                    l.strip_prefix('║')?.strip_suffix('║').map(str::to_owned)
                })
                .collect::<Option<Vec<_>>>()?;
            let command: Vec<_> = command
                .iter()
                .take_while(|l| {
                    let l = l.trim();
                    !l.starts_with("▸ 1. ") && !l.starts_with("1. ")
                })
                .map(|l| l.strip_prefix("  ").unwrap_or(l).trim_end())
                .collect();
            dialog.prompt = Some(
                std::iter::once(first.as_str())
                    .chain(command)
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
        // Retain the native body cells and live cursor; only the outer repaint is ignored.
        dialog.text = std::iter::once(first)
            .chain(raw[span.start + 1..span.end].iter().cloned())
            .collect::<Vec<_>>()
            .join("\n");
    }
    Some(dialog)
}
fn hermes_dialog_line(line: &str) -> String {
    let line = plain(line);
    let line = line.trim();
    if let Some((at, c)) = line.char_indices().next_back()
        && matches!(c, '┃' | '│' | '║')
    {
        let before = &line[..at];
        let content = before.trim_end();
        if content.ends_with(['║', '╗', '╝'])
            || (!line.starts_with('║') && before.len() - content.len() >= 2)
        {
            return content.to_string();
        }
    }
    line.to_string()
}

fn hermes_approval_dialog(screen: &str) -> Option<Dialog> {
    let lines: Vec<_> = screen.lines().map(hermes_dialog_line).collect();
    let bottom = lines
        .iter()
        .rposition(|l| l.starts_with('╚') && l.ends_with('╝'))?;
    let bar = lines
        .iter()
        .rposition(|l| l.starts_with("─ ") && l.contains(" │ "))?;
    if bar < bottom
        || lines[bottom + 1..bar]
            .iter()
            .chain(&lines[bar + 1..])
            .any(|l| !l.is_empty())
    {
        return None;
    }
    let top = lines[..bottom]
        .iter()
        .rposition(|l| l.starts_with('╔') && l.ends_with('╗'))?;
    let inner: Vec<_> = lines[top + 1..bottom]
        .iter()
        .map(|l| l.strip_prefix('║')?.strip_suffix('║').map(str::trim))
        .collect::<Option<Vec<_>>>()?;
    if !inner.first()?.starts_with("⚠ approval required · ") {
        return None;
    }
    let footer = *inner.last()?;
    let first = inner
        .iter()
        .position(|l| l.starts_with("▸ 1. ") || l.starts_with("1. "))?;
    let options = &inner[first..inner.len() - 1];
    if !(3..=5).contains(&options.len())
        || footer
            != format!(
                "↑/↓ select · Enter confirm · 1-{} quick pick · Esc/Ctrl+C deny",
                options.len()
            )
    {
        return None;
    }
    let mut selected = None;
    let mut labels = Vec::new();
    for (i, line) in options.iter().enumerate() {
        let label = if let Some(label) = line.strip_prefix("▸ ") {
            if selected.replace(i).is_some() {
                return None;
            }
            label
        } else {
            line
        };
        let (number, label) = label.split_once(". ")?;
        if number.parse::<usize>().ok()? != i + 1 {
            return None;
        }
        labels.push(label);
    }
    if labels.first() != Some(&"Allow once")
        || labels.pop()? != "No, and tell Hermes what to do instead"
        || labels.last() != Some(&"Deny")
        || labels[1..labels.len() - 1]
            .iter()
            .any(|l| !matches!(*l, "Allow this session" | "Always allow"))
        || selected? >= labels.len()
    {
        return None;
    }
    Some(Dialog {
        text: inner
            .iter()
            .map(|l| l.strip_prefix("▸ ").unwrap_or(l))
            .collect::<Vec<_>>()
            .join("\n"),
        choices: labels
            .into_iter()
            .enumerate()
            .map(|(i, label)| Choice {
                key: (i + 1).to_string(),
                label: label.to_string(),
                keys: vec![(i + 1).to_string()],
            })
            .collect(),
        inputs: 0,
        prompt: Some(inner[0].to_string()),
        active_tab: None,
        confirm_key: None,
    })
}

fn hermes_question_dialog(screen: &str) -> Option<Dialog> {
    let lines: Vec<_> = screen.lines().map(hermes_dialog_line).collect();
    let bar = lines
        .iter()
        .rposition(|l| l.starts_with("─ ") && l.contains(" │ "))?;
    if lines[bar + 1..].iter().any(|l| !l.is_empty()) {
        return None;
    }
    let end = lines[..bar].iter().rposition(|l| !l.is_empty())?;
    let footer = lines[..=end]
        .iter()
        .rposition(|l| l.starts_with("0/1 answered · "))?;
    let hint: String = lines[footer..=end]
        .iter()
        .flat_map(|l| l.chars().filter(|c| !c.is_whitespace()))
        .collect();
    if hint
        != "0/1answered·↑/↓select·Enterconfirmandcontinue·Tab/Shift+Tabswitchquestion·Esc/Ctrl+Ccancel"
    {
        return None;
    }
    let top = lines[..footer]
        .iter()
        .rposition(|l| l == "ask 1 question")?;
    let prompt = lines.get(top + 1)?.strip_prefix("▸ ")?.to_string();
    let mut options = Vec::new();
    let mut selected = None;
    for (i, line) in lines[top + 2..footer].iter().enumerate() {
        let label = if let Some(label) = line.strip_prefix("▸ ") {
            if selected.replace(i).is_some() {
                return None;
            }
            label
        } else {
            line.as_str()
        };
        let (number, label) = label.split_once(". ")?;
        if number.parse::<usize>().ok()? != i + 1 {
            return None;
        }
        options.push(label.to_string());
    }
    if options.len() < 2 || options.pop()?.as_str() != "Other (type your answer)" {
        return None;
    }
    let selected = selected.filter(|&i| i <= options.len())?;
    let text = lines[top..=end]
        .iter()
        .map(|l| l.strip_prefix("▸ ").unwrap_or(l))
        .collect::<Vec<_>>()
        .join("\n");
    Some(Dialog {
        text,
        choices: options
            .into_iter()
            .enumerate()
            .map(|(i, label)| Choice {
                key: (i + 1).to_string(),
                label,
                keys: std::iter::repeat_n(
                    if i < selected { "Up" } else { "Down" }.to_string(),
                    i.abs_diff(selected),
                )
                .chain(std::iter::once("Enter".to_string()))
                .collect(),
            })
            .collect(),
        inputs: 0,
        prompt: Some(prompt),
        active_tab: None,
        confirm_key: None,
    })
}
fn permission_dialog(screen: &str) -> Option<Dialog> {
    let raw: Vec<_> = screen.lines().collect();
    let lines: Vec<_> = raw.iter().map(|l| plain(l)).collect();
    let top = lines
        .iter()
        .rposition(|l| l.contains("△ Permission required"))?;
    let bottom = (top + 1..lines.len()).find(|&i| {
        lines[i].contains("Allow once")
            && lines[i].contains("Always allow")
            && lines[i].contains("Reject")
            && lines[i].contains("enter")
            && lines[i].contains("confirm")
    })?;
    if lines[bottom + 1..].iter().any(|l| {
        !l.trim_matches(|c: char| c.is_whitespace() || c == '┃')
            .is_empty()
            && !l.starts_with('─')
    }) {
        return None;
    }
    let controls = lines[bottom]
        .trim_matches(|c: char| c.is_whitespace() || c == '┃')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if controls != "Allow once Always allow Reject ctrl+f fullscreen ⇆ select enter confirm" {
        return None;
    }
    let accent = raw[bottom].split("\x1b[").find_map(|s| {
        s.strip_prefix("38;")
            .and_then(|s| s.split_once('m'))
            .map(|(code, _)| code)
    })?;
    let selected = highlighted_background(raw[bottom], Some(&format!("48;{accent}")))?;
    let labels = ["Allow once", "Always allow", "Reject"];
    let at = labels.iter().position(|l| selected.trim() == *l)?;
    let prompt = lines[top..bottom]
        .iter()
        .map(|l| l.trim_matches(|c: char| c.is_whitespace() || c == '┃'))
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let pattern = prompt.strip_prefix(
        "△ Permission required\nThis will always allow the following patterns for this project.\n",
    );
    if at == 1 && !pattern.is_some_and(|p| p.starts_with("- ") && !p[2..].trim().is_empty())
        || at != 1 && pattern.is_some()
    {
        return None;
    }
    let mut text = format!("{prompt}\nSelected: {}", labels[at]);
    let choices = labels
        .iter()
        .enumerate()
        .map(|(i, label)| {
            let direction = if at > i { "Left" } else { "Right" };
            let mut keys = vec![direction.into(); i.abs_diff(at)];
            if i == at || at != 1 && i != 1 {
                keys.push("Enter".into());
            }
            let label = if i == 1 {
                match pattern {
                    Some(pattern) => format!("Always allow\n{pattern}"),
                    None => "Review permission pattern".to_string(),
                }
            } else if at == 1 {
                if i == 0 {
                    "Back to Allow once"
                } else {
                    "Select Reject"
                }
                .to_string()
            } else {
                (*label).to_string()
            };
            text.push_str(&format!("\n{}. {label}", i + 1));
            Choice {
                key: (i + 1).to_string(),
                label,
                keys,
            }
        })
        .collect();
    Some(Dialog {
        text,
        choices,
        inputs: 0,
        confirm_key: pattern.map(|_| "2".to_string()),
        prompt: Some(prompt),
        active_tab: None,
    })
}

fn trust_dialog(screen: &str) -> Option<Dialog> {
    let lines: Vec<_> = screen.lines().map(plain).collect();
    let first = lines.iter().position(|l| {
        l.trim_start().starts_with("❯ No, exit") || l.trim_start().starts_with("No, exit")
    })?;
    let second = lines.iter().position(|l| {
        l.trim_start().trim_start_matches('❯').trim() == "Yes, I trust this folder"
    })?;
    let footer = lines[second + 1..]
        .iter()
        .position(|l| l.trim() == "Enter to confirm · Esc to cancel")?
        + second
        + 1;
    if lines[first].trim_start().trim_start_matches('❯').trim() != "No, exit"
        || second != first + 1
        || lines[second + 1..footer]
            .iter()
            .any(|l| !l.trim().is_empty() && !l.starts_with(['─', '╰']))
        || lines[footer + 1..]
            .iter()
            .any(|l| !l.trim().is_empty() && !l.starts_with(['─', '╰']))
    {
        return None;
    }
    let top = (0..first).rev().find(|&i| lines[i].starts_with('─'))?;
    let selected = match (
        lines[first].trim_start().starts_with('❯'),
        lines[second].trim_start().starts_with('❯'),
    ) {
        (true, false) => 0,
        (false, true) => 1,
        _ => return None,
    };
    let prompt = lines[top + 1..first]
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let choices = ["No, exit", "Yes, I trust this folder"]
        .iter()
        .enumerate()
        .map(|(i, label)| {
            let mut keys = Vec::new();
            if i != selected {
                keys.push(if i > selected {
                    "Down".into()
                } else {
                    "Up".into()
                });
            }
            keys.push("Enter".into());
            Choice {
                key: (i + 1).to_string(),
                label: (*label).into(),
                keys,
            }
        })
        .collect();
    Some(Dialog {
        text: format!("{prompt}\n1. No, exit\n2. Yes, I trust this folder"),
        choices,
        inputs: 0,
        prompt: Some(prompt),
        active_tab: None,
        confirm_key: None,
    })
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum QuestionKind {
    Claude,
    Codex,
    OpenCode,
}

fn question_footer(line: &str) -> Option<QuestionKind> {
    let t = line
        .trim_matches(|c: char| c.is_whitespace() || matches!(c, '│' | '┃'))
        .to_lowercase();
    if t.starts_with("enter to select")
        && (t.contains("tab/arrow") || t.contains("↑/↓ to navigate"))
    {
        Some(QuestionKind::Claude)
    } else if (t.starts_with("tab to add notes") || t.starts_with("tab or esc to clear notes"))
        && t.contains("enter to submit answer")
    {
        Some(QuestionKind::Codex)
    } else if (t.starts_with("↑↓ select") || t.starts_with("⇆ tab"))
        && ["enter submit", "enter toggle", "enter edit", "enter done"]
            .iter()
            .any(|v| t.contains(v))
        && t.contains("esc")
    {
        Some(QuestionKind::OpenCode)
    } else {
        None
    }
}
fn dialog_frame_tail(line: &str) -> bool {
    let t = line.trim_matches(|c: char| c.is_whitespace() || matches!(c, '│' | '┃'));
    t.is_empty() || t.starts_with(['─', '╰'])
}

pub(crate) fn live_question_footer(lines: &[String]) -> Option<(usize, QuestionKind)> {
    lines.iter().enumerate().rev().find_map(|(i, l)| {
        if let Some(kind) = question_footer(l)
            && lines[i + 1..].iter().all(|l| dialog_frame_tail(l))
        {
            return Some((i, kind));
        }
        if !l.trim_start().to_lowercase().starts_with("tab ") {
            return None;
        }
        let end = i
            + 1
            + lines[i + 1..]
                .iter()
                .take_while(|l| !dialog_frame_tail(l))
                .count();
        if end == i + 1 || !lines[end..].iter().all(|l| dialog_frame_tail(l)) {
            return None;
        }
        let control = lines[i..end]
            .iter()
            .flat_map(|l| l.split_whitespace())
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        matches!(
            control.as_str(),
            "tab to add notes | enter to submit answer | esc to interrupt"
                | "tab or esc to clear notes | enter to submit answer"
        )
        .then_some((i, QuestionKind::Codex))
    })
}

pub(crate) fn codex_question_header(line: &str) -> bool {
    let Some(t) = line.trim().strip_prefix("Question ") else {
        return false;
    };
    let (ratio, rest) = t.split_once(' ').unwrap_or((t, ""));
    ratio.split_once('/').is_some_and(|(a, b)| {
        !a.is_empty()
            && !b.is_empty()
            && a.chars().all(|c| c.is_ascii_digit())
            && b.chars().all(|c| c.is_ascii_digit())
    }) && (rest.is_empty() || (rest.starts_with('(') && rest.ends_with("unanswered)")))
}

fn question_dialog(screen: &str) -> Option<Dialog> {
    let raw: Vec<_> = screen.lines().collect();
    let lines: Vec<_> = raw.iter().map(|l| plain(l)).collect();
    let inner = |l: &str| {
        l.trim_matches(|c: char| c.is_whitespace() || matches!(c, '│' | '┃'))
            .to_string()
    };
    let framed_header = |i: usize| {
        (0..i)
            .rev()
            .find(|&j| lines[j].starts_with(['─', '╭']))
            .is_some_and(|j| lines[j + 1..i].iter().all(|l| l.trim().is_empty()))
    };
    let multi = lines
        .iter()
        .enumerate()
        .rfind(|(i, l)| l.starts_with('←') && l.contains("✔ Submit") && framed_header(*i))
        .map(|(i, _)| i);
    let single = lines
        .iter()
        .enumerate()
        .rfind(|(i, l)| l.trim().starts_with(['☐', '☒']) && framed_header(*i))
        .map(|(i, _)| i);
    let footer = live_question_footer(&lines);
    let review = multi.filter(|&i| {
        lines[i..].iter().any(|l| inner(l) == "Review your answers")
            && lines[i..]
                .iter()
                .any(|l| inner(l) == "Ready to submit your answers?")
    });
    let (end, kind) = footer.or_else(|| review.map(|_| (lines.len(), QuestionKind::Claude)))?;
    if let Some(line) = lines.get(end) {
        let control = inner(line)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let plain = match kind {
            QuestionKind::Claude => matches!(
                control.as_str(),
                "enter to select · tab/arrow keys to navigate · esc to cancel"
                    | "enter to select · ↑/↓ to navigate · esc to cancel"
                    | "enter to select · ↑/↓ to navigate · ctrl+g to edit in vim · esc to cancel"
            ),
            QuestionKind::Codex => {
                control == "tab to add notes | enter to submit answer | esc to interrupt"
            }
            QuestionKind::OpenCode => matches!(
                control.as_str(),
                "⇆ tab ↑↓ select enter toggle esc dismiss"
                    | "↑↓ select enter toggle esc dismiss"
                    | "↑↓ select enter submit esc dismiss"
            ),
        };
        if !plain {
            return None;
        }
    }
    if end < lines.len()
        && lines[end + 1..].iter().any(|l| {
            let t = inner(l);
            !t.is_empty() && !t.starts_with(['─', '╰'])
        })
    {
        return None;
    }
    let top = match kind {
        QuestionKind::Claude => multi.or(single).filter(|&i| i < end)?,
        QuestionKind::Codex => lines[..end]
            .iter()
            .rposition(|l| codex_question_header(l))?,
        QuestionKind::OpenCode => lines[..end]
            .iter()
            .rposition(|l| l.trim_start().starts_with('┃') && inner(l) == "Questions")?,
    };
    let accent = (kind == QuestionKind::OpenCode)
        .then(|| {
            raw[top].split_once('┃')?.0.rsplit("\x1b[").find_map(|s| {
                s.strip_prefix("38;")
                    .and_then(|s| s.split_once('m'))
                    .map(|(c, _)| c)
            })
        })
        .flatten();
    let option = |i: usize| {
        let t = inner(&lines[i]);
        let r = t.trim_start_matches(['›', '❯', '»']).trim_start();
        let n = r.len() - r.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if n == 0 || !r[n..].starts_with(". ") {
            return None;
        }
        let key = r[..n].to_string();
        let label = r[n + 2..].trim().to_string();
        let column = lines[i][..lines[i].find(r)?].chars().count();
        let selected = if kind == QuestionKind::OpenCode {
            accent.is_some_and(|c| raw[i].contains(&format!("\x1b[38;{c}m{key}.")))
        } else {
            t.starts_with(['›', '❯', '»'])
        };
        Some((key, label, column, selected))
    };
    let mut proof = (top..end)
        .filter_map(|i| option(i).and_then(|(_, _, column, selected)| selected.then_some(column)));
    let column = match proof.next() {
        Some(column) => column,
        None if kind == QuestionKind::Claude => {
            let mut submit_cursor = (top..end).filter(|&i| {
                inner(&lines[i])
                    .strip_prefix('❯')
                    .is_some_and(|label| label.trim() == "Submit")
            });
            submit_cursor.next()?;
            if submit_cursor.next().is_some() {
                return None;
            }
            (top..end).find_map(|i| option(i).map(|(_, _, column, _)| column))?
        }
        None => return None,
    };
    if proof.next().is_some() {
        return None;
    }
    let mut rows: Vec<(Choice, usize, bool)> = Vec::new();
    let mut head = Vec::new();
    let mut selected = None;
    let mut position = 0;
    let mut submit = None;
    let mut separated = false;
    let mut divider_after = None;
    for (i, line) in lines.iter().enumerate().take(end).skip(top) {
        let t = inner(line);
        let cursor = t.starts_with(['›', '❯', '»']);
        let r = t.trim_start_matches(['›', '❯', '»']).trim_start();
        if let Some((key, mut label, at, current)) = option(i) {
            if at != column
                || key.len() != 1
                || key.parse::<usize>().ok() != Some(rows.len() + 1)
                || (separated && review.is_some())
            {
                return None;
            }
            if kind == QuestionKind::Codex
                && let Some(at) = label.find("  ")
            {
                label = format!("{}\n{}", label[..at].trim(), label[at..].trim());
            }
            if current && selected.replace(position).is_some() {
                return None;
            }
            rows.push((
                Choice {
                    key,
                    label,
                    keys: Vec::new(),
                },
                position,
                false,
            ));
            position += 1;
        } else if r == "Submit" && !rows.is_empty() {
            if cursor && selected.replace(position).is_some() {
                return None;
            }
            submit = Some(position);
            position += 1;
        } else if t.is_empty() {
            continue;
        } else if t.starts_with(['─', '╰']) {
            separated = true;
            if !rows.is_empty() {
                divider_after = Some(rows.len());
            }
        } else if let Some((choice, _, _)) = rows.last_mut() {
            if review.is_some() || separated || cursor || line.starts_with(['⏺', '•', '>']) {
                return None;
            }
            choice.label.push('\n');
            choice.label.push_str(&t);
        } else {
            head.push(t);
        }
    }
    let selected = selected?;
    let last = rows.len().checked_sub(1)?;
    let label = |i: usize| {
        let first = rows[i].0.label.lines().next().unwrap_or("").trim();
        ["[ ] ", "[✔] ", "[✓] "]
            .into_iter()
            .find_map(|mark| first.strip_prefix(mark))
            .unwrap_or(first)
    };
    let entry = if review.is_some() {
        if rows.len() != 2
            || label(0) != "Submit answers"
            || label(1) != "Cancel"
            || submit.is_some()
        {
            return None;
        }
        None
    } else {
        let at = if kind == QuestionKind::Claude && label(last) == "Chat about this" {
            if divider_after != Some(last) || rows[last].0.label.trim() != "Chat about this" {
                return None;
            }
            last.checked_sub(1)?
        } else {
            last
        };
        let known = match kind {
            QuestionKind::Claude => {
                matches!(label(at), "Type something." | "Type something")
                    && rows[at].0.label.lines().count() == 1
            }
            QuestionKind::Codex => label(at) == "None of the above",
            QuestionKind::OpenCode => {
                label(at) == "Type your own answer" && rows[at].0.label.lines().count() == 1
            }
        };
        if at == 0 || !known || rows[at].1 == selected {
            return None;
        }
        if let Some(target) = submit
            && (kind != QuestionKind::Claude || target != rows[at].1 + 1)
        {
            return None;
        }
        Some(at)
    };
    for (i, row) in rows.iter_mut().enumerate() {
        row.2 = entry == Some(i);
    }
    let active_tab = if kind == QuestionKind::Claude {
        multi.and_then(|i| highlighted(raw[i])).or_else(|| {
            single.map(|i| {
                inner(&lines[i])
                    .trim_start_matches(['☐', '☒'])
                    .trim()
                    .to_string()
            })
        })
    } else {
        None
    };
    if let Some(tab) = &active_tab {
        head.push(format!("Active tab: {tab}"));
    }
    let prompt = head.join("\n");
    let mut text = prompt.clone();
    for (c, _, _) in &rows {
        text.push_str(&format!("\n{}. {}", c.key, c.label));
    }
    let sequence = |target: usize| {
        let direction = if target < selected { "Up" } else { "Down" };
        let mut keys = vec![direction.to_string(); target.abs_diff(selected)];
        keys.push("Enter".into());
        keys
    };
    let mut choices: Vec<_> = rows
        .into_iter()
        .filter_map(|(mut c, at, entry)| {
            if entry {
                return None;
            }
            c.keys = sequence(at);
            Some(c)
        })
        .collect();
    if let Some(at) = submit {
        choices.push(Choice {
            key: "Enter".into(),
            label: "Submit selections".into(),
            keys: sequence(at),
        });
    }
    if kind == QuestionKind::Claude && multi.is_some() && review.is_none() {
        for (key, label) in [
            ("BTab", "Previous question"),
            ("Tab", "Next question / review"),
        ] {
            choices.push(Choice {
                key: key.into(),
                label: label.into(),
                keys: vec![key.into()],
            });
        }
    }
    if kind == QuestionKind::OpenCode && lines.get(end).is_some_and(|l| l.contains("⇆ tab")) {
        choices.push(Choice {
            key: "Tab".into(),
            label: "Review / submit selections".into(),
            keys: vec!["Tab".into()],
        });
    }
    Some(Dialog {
        text,
        choices,
        inputs: 0,
        prompt: Some(prompt),
        active_tab,
        confirm_key: None,
    })
}

fn highlighted(raw: &str) -> Option<String> {
    highlighted_background(raw, None)
}
fn highlighted_background(raw: &str, wanted: Option<&str>) -> Option<String> {
    let mut background = false;
    let mut selected = String::new();
    for chunk in raw.split('\x1b') {
        if let Some(sgr) = chunk.strip_prefix('[').and_then(|s| s.split_once('m')) {
            let (code, text) = sgr;
            if code == "0" || code.split(';').any(|c| c == "49" || c == "27") {
                background = false;
            }
            if code.starts_with("48;") || code == "7" {
                background = wanted.is_none_or(|wanted| wanted == code);
            }
            if background {
                selected.push_str(text);
            }
        } else if background {
            selected.push_str(chunk);
        }
    }
    let selected = selected.trim().trim_start_matches(['☐', '☒', '✔']).trim();
    (!selected.is_empty()).then(|| selected.to_string())
}

/// `l` is no dialog choice: unnumbered, or Claude Code's input box right under its top rule
/// (plain, or "──── title ────"), holding typed or suggested text ("❯ 0.12.0 …" read as a menu
/// live, 2026-10-23). Dialog choices sit under their question or header line instead.
const TRUST_CHOICES: [&str; 2] = ["no, exit", "yes, i trust this folder"];
fn trust_choice(line: &str) -> bool {
    TRUST_CHOICES.contains(
        &plain(line)
            .trim_start_matches(['❯', '›', '»', ' '])
            .trim()
            .to_lowercase()
            .as_str(),
    )
}
pub(crate) fn not_a_choice(above: Option<&str>, l: &str) -> bool {
    !(menu_row(l) || trust_choice(l))
        || above.is_some_and(|a| {
            let a = plain(a);
            let a = a.trim();
            a.starts_with("────") && a.ends_with('─')
        })
}
fn codex_root() -> PathBuf {
    std::env::var_os("CODEX_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".codex")
        })
}
/// The named keys `session keys` may press. A closed set: free text is `session prompt`'s job.
const KEYS: [&str; 10] = [
    "Escape", "Enter", "Tab", "BTab", "Up", "Down", "Left", "Right", "BSpace", "Space",
];
/// The tmux key name for an allowed key, or None for anything else. tmux's own names for these
/// keys are the names above; a single digit, `y` or `n` is sent as that one character.
pub(crate) fn web_dialog_key(key: &str) -> bool {
    matches!(
        key,
        "Escape" | "Tab" | "BTab" | "C-c" | "Left" | "Up" | "Down" | "Right" | "Enter" | "Space"
    ) || (key.len() == 1 && key.as_bytes()[0].is_ascii_digit())
}
fn key_name(key: &str) -> Option<&str> {
    let single = key.len() == 1 && (key.as_bytes()[0].is_ascii_digit() || key == "y" || key == "n");
    (KEYS.contains(&key) || single).then_some(key)
}
fn allowed_keys() -> String {
    format!(
        "{}, 0-9, y, n; r and f only on Codex's 'open in another app' dialog",
        KEYS.join(", ")
    )
}
/// `r` (retry) and `f` (fork) answer Codex's dialog for a conversation open in another app, and
/// only while it is on screen: anywhere else they would be typed as text.
fn lock_dialog_key(key: &str, screen: &str) -> bool {
    matches!(key, "r" | "f") && screen.contains("open in another app") && screen.contains("retry")
}

#[derive(Clone)]
struct ScreenState {
    status: &'static str,
    draft: Option<String>,
    signature: Option<u64>,
    /// Context used, percent, as the harness's own footer shows it.
    context: Option<u8>,
}
fn screen_state(
    harness: &str,
    raw: &str,
    title: &str,
    context: &crate::context::Config,
) -> ScreenState {
    use std::hash::{Hash, Hasher};
    let mut signature = std::hash::DefaultHasher::new();
    raw.hash(&mut signature);
    title.hash(&mut signature);
    ScreenState {
        status: activity(
            harness,
            &if harness == "hermes" {
                raw.to_string()
            } else {
                crate::composing::without_draft(harness, raw)
            },
            title,
        ),
        draft: crate::composing::draft(harness, raw),
        signature: Some(signature.finish()),
        context: crate::context::reading(harness, raw, context),
    }
}
/// The status `session list` reads from this screen and title. The app's status watcher compares
/// it with the last one to know when the list is out of date.
pub fn screen_status(harness: &str, raw: &str, title: &str) -> &'static str {
    activity(
        harness,
        &if harness == "hermes" {
            raw.to_string()
        } else {
            crate::composing::without_draft(harness, raw)
        },
        title,
    )
}
#[derive(Debug)]
pub(crate) enum PromptSend {
    Held(&'static str),
    AwaitingPaste,
    Sent,
    OutcomeUnknown,
    Mixed,
    NotSent,
    NotSentBecause(String),
}
#[cfg(test)]
type RestoreHook = Box<dyn Fn(&Core)>;
#[cfg(test)]
thread_local! {
    /// A test runs something between the early checks of a restore and its bootstrap.
    pub(crate) static BEFORE_BOOTSTRAP: std::cell::RefCell<Option<RestoreHook>> =
        const { std::cell::RefCell::new(None) };
}

/// What a reading of the registry and the server says is lost (`Core::read_lost`).
struct LostReading {
    server: Option<String>,
    lost: Vec<Run>,
    survived: Vec<Run>,
    names: HashMap<String, String>,
    /// Every run the registry records.
    runs: Vec<Run>,
}

/// Whether the run a session has now is the one a rule saw. A run that has since ended is fine (the
/// later steps refuse a run that exists); nothing seen (no registration) checks nothing.
fn run_matches(seen: &Seen, current: Option<&Run>) -> bool {
    current.is_none_or(|run| seen.agent.is_none() || seen.run.as_deref() == Some(run.id.as_str()))
}

/// A status read (`session_get`) is of the registration and run that were checked.
pub(crate) fn same_session_run(view: &Value, a: &Agent, seen: &Seen) -> Result<()> {
    ensure!(
        view["agent_id"].as_str().is_none_or(|id| id == a.id),
        "changed: {} is not the session you asked about; ask again",
        a.name
    );
    let now = view["run_id"].as_str().filter(|r| !r.is_empty());
    ensure!(
        seen.agent.is_none() || now.is_none_or(|now| seen.run.as_deref() == Some(now)),
        "stale_run: expected-run does not match current run"
    );
    Ok(())
}
/// `session close` keeps a session that has not settled: a turn in progress or a question a person
/// still has to answer must not be thrown away by closing.
fn close_ready(name: &str, status: &str) -> Result<()> {
    ensure!(
        !matches!(status, "working" | "blocked"),
        "busy: {name} is {status}; close only a settled session, or stop one on purpose with `pctl agent terminate`"
    );
    Ok(())
}
/// The registered project a new session belongs to when `--project` is not given: the caller's own
/// (`PCTL_AGENT_ID`: a main's workers land in the main's project wherever they run), else the
/// deepest project whose root holds `cwd`, or whose repository `cwd` is a worktree of.
fn project_for(r: &Registry, cwd: &Path) -> Option<crate::Project> {
    let mine = std::env::var("PCTL_AGENT_ID")
        .ok()
        .and_then(|id| r.agents.iter().find(|a| a.id == id))
        .and_then(|a| r.projects.iter().find(|p| p.id == a.project_id));
    let repo = crate::worktree::project_root(cwd);
    mine.or_else(|| {
        r.projects
            .iter()
            .filter(|p| cwd.starts_with(&p.root) || Path::new(&p.root) == repo)
            .max_by_key(|p| p.root.len())
    })
    .cloned()
}
/// Who closes a session.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Closer<'a> {
    /// A person at a terminal (no `PCTL_AGENT_ID`), the app or the phone: any session.
    Person,
    /// A registered session may close any project, but never itself.
    Session(&'a str),
}

/// An id this state's registry does not know is refused: close is the destructive one, so a caller
/// that cannot be checked fails closed.
fn close_caller(r: &Registry, target: &Agent, closer: Closer) -> Result<()> {
    let caller = match closer {
        Closer::Person => return Ok(()),
        Closer::Session(id) => id,
    };
    let me = r.agents.iter().find(|x| x.id == caller).with_context(|| {
        format!(
            "ownership_denied: caller id {caller} is not a session of this state; unset PCTL_AGENT_ID to close as a person"
        )
    })?;
    let name = &target.name;
    ensure!(
        me.id != target.id,
        "ownership_denied: {name} runs this command; a session cannot close itself"
    );
    Ok(())
}

impl Core {
    pub(crate) fn by_name<'a>(&self, r: &'a Registry, name: &str) -> Result<&'a Agent> {
        let found: Vec<_> = r.agents.iter().filter(|a| a.name == name).collect();
        match found[..] {
            [a] => {
                check_expected(self, r, a)?;
                Ok(a)
            }
            [] => bail!("not_found: no session named {name}"),
            _ => bail!(
                "ambiguous: {} sessions are named {name}; use agent IDs",
                found.len()
            ),
        }
    }
    /// The live pane of an agent's current run.
    fn pane_of<'a>(
        r: &Registry,
        a: &Agent,
        panes: Option<&'a [crate::Pane]>,
    ) -> Option<&'a crate::Pane> {
        let run = r.runs.iter().find(|x| x.agent_id == a.id)?;
        panes?
            .iter()
            .find(|p| p.pane == run.pane && p.run == run.id)
    }
    /// What each of `panes` is doing, read with one tmux call per 64 panes instead of two per pane.
    /// tmux stops a command list at its first error, so a pane that is gone makes the call fail or
    /// come back short; those panes are left out and the caller asks for them one by one.
    fn activities(&self, panes: &[(&str, &str)]) -> HashMap<String, ScreenState> {
        self.activities_and_clients(panes).0
    }
    /// The same, and the server's clients (`list-clients` as `person_inputs` reads them) from the
    /// last of those calls: a list is then two tmux calls in all, the panes and this one. None when
    /// that call failed (ask for the clients on their own then).
    fn activities_and_clients(
        &self,
        panes: &[(&str, &str)],
    ) -> (HashMap<String, ScreenState>, Option<String>) {
        let mut known = HashMap::new();
        let mut clients = None;
        let context = crate::context::Config::load();
        let chunks = panes.chunks(64).count();
        for (n, chunk) in panes.chunks(64).enumerate() {
            // Each pane's screen is followed by a line only this call can write: a screen that
            // prints something alike cannot end its own part early or start another's.
            let mark = Uuid::new_v4().simple().to_string();
            // The pane comes from tmux's own format: a literal "%1" would be read as a strftime code.
            let line = format!("{mark} #{{pane_id}} #{{pane_title}} {mark}");
            let mut args: Vec<String> = vec![];
            for (p, _) in chunk {
                let p = p.to_string();
                args.extend(["capture-pane", "-p", "-e", "-t", &p, ";"].map(String::from));
                args.extend(["display-message", "-p", "-t", &p, &line, ";"].map(String::from));
            }
            // The clients ride on the last call, after a line of their own (a pane named by
            // `-t`, so the call stays one a control connection may run).
            let tail = format!("{mark} clients {mark}");
            if n + 1 == chunks {
                args.extend(
                    ["display-message", "-p", "-t", chunk[0].0, &tail, ";"].map(String::from),
                );
                args.extend(
                    [
                        "list-clients",
                        "-F",
                        "#{pane_id}\t#{client_activity}\t#{client_control_mode}",
                    ]
                    .map(String::from),
                );
            } else {
                args.pop();
            }
            let Ok(out) = self.tm(&args.iter().map(String::as_str).collect::<Vec<_>>()) else {
                continue;
            };
            let (out, listed) = match out.split_once(&format!("{tail}\n")) {
                Some((panes, clients)) => (panes.to_string(), Some(clients.to_string())),
                // No client at all: nothing after the line.
                None => match out.strip_suffix(&tail) {
                    Some(panes) if n + 1 == chunks => (panes.to_string(), Some(String::new())),
                    _ => (out.clone(), None),
                },
            };
            let (mut got, mut screen) = (vec![], String::new());
            for l in out.trim_end_matches('\n').split('\n') {
                let Some(rest) = l.strip_prefix(&format!("{mark} ")) else {
                    screen.push_str(l);
                    screen.push('\n');
                    continue;
                };
                let Some((pane, title)) = rest
                    .strip_suffix(&format!(" {mark}"))
                    .and_then(|m| m.split_once(' '))
                else {
                    break;
                };
                let harness = chunk
                    .iter()
                    .find(|(p, _)| *p == pane)
                    .map_or("", |(_, h)| *h);
                got.push((
                    pane,
                    screen_state(harness, screen.trim_end_matches('\n'), title, &context),
                ));
                screen.clear();
            }
            if got.len() == chunk.len() && got.iter().zip(chunk).all(|((p, _), (c, _))| p == c) {
                known.extend(got.into_iter().map(|(p, a)| (p.to_string(), a)));
                clients = clients.or(listed);
            }
        }
        (known, clients)
    }
    fn view(
        &self,
        r: &Registry,
        a: &Agent,
        panes: Option<&[crate::Pane]>,
        known: &HashMap<String, ScreenState>,
        signals: &crate::refresh::SessionSignals,
        paths: &mut HashMap<String, Option<String>>,
    ) -> Value {
        let run = r.runs.iter().find(|x| x.agent_id == a.id);
        let pane = Self::pane_of(r, a, panes);
        let mut draft = None;
        let mut screen_signature = None;
        let (process, status) = match (run, pane) {
            (None, _) => ("stopped", "stopped"),
            (Some(_), None) => ("lost", "lost"),
            (Some(_), Some(p)) if p.dead => ("exited", "exited"),
            (Some(run), Some(p))
                if crate::check_identity(run, p).is_err()
                    || crate::process_start_cached(&p.pid).as_deref()
                        != Some(run.process_start.as_str()) =>
            {
                ("unknown", "unknown")
            }
            (Some(run), Some(p)) => {
                let screen = known.get(&p.pane).cloned().unwrap_or_else(|| {
                    self.tm(&["capture-pane", "-p", "-e", "-t", &p.pane])
                        .map_or(
                            ScreenState {
                                status: "unknown",
                                draft: None,
                                signature: None,
                                context: None,
                            },
                            |s| {
                                let title = self
                                    .tm(&["display-message", "-p", "-t", &p.pane, "#{pane_title}"])
                                    .unwrap_or_default();
                                screen_state(
                                    live_harness_pid(a, &p.pid),
                                    &s,
                                    &title,
                                    &crate::context::Config::load(),
                                )
                            },
                        )
                });
                draft = screen.draft;
                screen_signature = screen.signature;
                (
                    "running",
                    self.harness_status(&run.id, screen.status, signals).status,
                )
            }
        };
        // A harness updating itself quits and starts again: that is not the end of its run.
        let update = update::in_progress(self, &a.id);
        let status = if update.is_some() { "updating" } else { status };
        let at = std::time::SystemTime::now().duration_since(UNIX_EPOCH);
        let last_input = run.and_then(|run| signals.people.get(&run.id).copied());
        let ours =
            run.and_then(|run| crate::tellq::typed(&self.state, &a.name, &run.id, last_input));
        let live_harness = pane.map_or(harness(&a.argv), |p| live_harness_pid(a, &p.pid));
        let chip = live_harness == "hermes"
            && draft
                .as_ref()
                .is_some_and(|draft| crate::composing::hermes_chip(draft));
        let drafting = draft.as_ref().is_some_and(|draft| {
            !draft.is_empty()
                && (chip
                    || !ours.as_ref().is_some_and(|text| {
                        crate::composing::own_fragment_for(
                            live_harness,
                            draft,
                            text,
                            run.and_then(|run| {
                                self.paste_owned(a, &run.id, text, last_input, draft)
                            })
                            .as_deref(),
                        )
                    }))
        });
        let recent = last_input.is_some_and(|last| {
            at.as_ref()
                .map_or(true, |at| crate::composing::recent(last, *at))
        });
        let queued = crate::tellq::len(&self.state, &a.name);
        let held_since =
            run.and_then(|run| crate::tellq::held_since(&self.state, &a.name, &run.id));
        let held_since = held_since.filter(|_| {
            live_harness != "hermes"
                || crate::tellq::hermes_input_wait(process, status, drafting || recent)
        });
        let hermes_wait = live_harness == "hermes" && queued > 0 && held_since.is_some();
        let cleanup_hold = queued > 0
            && run.is_some_and(|run| {
                crate::tellq::cleanup_record(&self.state, &a.name, &run.id).is_some()
                    || crate::tellq::held_cleanup(&self.state, &a.name, &run.id)
            });
        let stalled = (drafting || recent || cleanup_hold || hermes_wait)
            && at.is_ok_and(|at| crate::tellq::stalled(held_since, last_input, at));
        let project = r.projects.iter().find(|p| p.id == a.project_id);
        let main = r.project_main(&a.project_id);
        let main_state = match &main {
            Err(_) => "ambiguous",
            Ok(Some(_)) if project.is_some_and(|p| p.main_agent_id.is_some()) => "explicit",
            Ok(Some(_)) => "legacy",
            Ok(None) if project.is_some_and(|p| p.main_agent_id.is_some()) => "unavailable",
            Ok(None) => "unset",
        };
        let mut value = json!({
            "name": a.name, "agent_id": a.id, "project": project.map(|p| &p.name),
            "project_id": a.project_id,
            "project_main": main.as_ref().ok().copied().flatten().is_some_and(|m| m.id == a.id),
            "project_main_state": main_state,
            "project_main_explicit": project.is_some_and(|p| p.main_agent_id.is_some()),
            "project_main_error": main.err().map(|e| e.to_string()),
            "cwd": a.cwd, "harness": harness(&a.argv), "conversation": a.conversation,
            "run_id": run.map(|x| &x.id), "pane": run.map(|x| &x.pane),
            "branch": a.worktree.as_ref().map(|w| &w.branch),
            "task": a.task, "read": a.read,
            "process": process, "status": status,
            "context_at_start": run.and_then(|x| x.context_at_start),
            "context_now": run.and_then(|x| x.context_now),
            "over_start_budget": run.is_some_and(|x| {
                x.context_at_start.is_some()
                    && crate::context::Config::load().over_budget(x.context_at_start)
            }),
            "tell_queue": queued,
            "tell_dropped": crate::tellq::dropped(&self.state, &a.name),
            "draft": drafting, "recent_person_input": recent, "composing": drafting || recent,
            "input_empty": draft.as_deref() == Some(""),
            "hermes_chip": chip,
            "tell_hold": if cleanup_hold {Some("cleanup")} else if queued>0 && (drafting || recent) {Some("typing")} else if hermes_wait {Some("hermes_ready")} else {None},
            "held_since": held_since, "tell_stalled": stalled,
            "tell_mixed": run.is_some_and(|run| crate::tellq::mixed(&self.state, &a.name, &run.id)),
            "viewer": crate::docs::is_viewer(&a.argv),
        });
        // The facts a refresh decides on, from the one reading it uses: `tell_pending` (files in
        // the queue), `tell_unresolved` (a delivery in flight, or this run's mixed record), and
        // `tell_holds`, one entry per file with `blocks_refresh`: dropped messages are listed
        // (`blocks_refresh` false) and never hold a refresh.
        let run_id = run.map(|r| r.id.as_str());
        match crate::tellq::observation(&self.state, &a.name, run_id) {
            Ok(q) => {
                value["tell_pending"] = q["pending"].clone();
                value["tell_unresolved"] = q["unresolved"].clone();
                if q["pending"] != 0 || q["unresolved"] != false || value["tell_dropped"] != 0 {
                    value["tell_holds"] =
                        json!(crate::tellq::holds(&self.state, &a.name, run_id, 10, true).ok());
                }
            }
            Err(e) => {
                value["tell_pending"] = Value::Null;
                value["tell_unresolved"] = Value::Null;
                value["tell_holds_error"] = json!(format!("{e:#}"));
            }
        }
        if queued > 0 {
            value["tell_screen_signature"] = json!(screen_signature);
        }
        if let Some(line) = update {
            value["update"] = json!(line);
        }
        // A shell session says what is in its foreground: the harness a person started in it and
        // since when, null for a bare shell. Other sessions have no such field.
        if is_shell(&a.argv) {
            value["foreground"] = json!(
                run.and_then(|r| crate::foreground::of_pane(&r.pid))
                    .map(|f| json!({"harness": f.harness, "since": f.since}))
            );
        }
        value
            .as_object_mut()
            .expect("session view is an object")
            .extend(
                self.build_fields(a, run, status, paths)
                    .as_object()
                    .expect("build fields are an object")
                    .clone(),
            );
        value
    }
    /// Keep each run's context figures from the screens just read: the latest, and the first one
    /// seen while the session read idle. Writes only when a figure changed.
    fn record_context(
        &self,
        r: Registry,
        panes: Option<&[crate::Pane]>,
        known: &HashMap<String, ScreenState>,
    ) -> Registry {
        let seen: Vec<(String, u8, bool)> = r
            .agents
            .iter()
            .filter_map(|a| {
                let run = r.runs.iter().find(|x| x.agent_id == a.id)?;
                let pane = Self::pane_of(&r, a, panes).filter(|p| !p.dead)?;
                let screen = known.get(&pane.pane)?;
                Some((run.id.clone(), screen.context?, screen.status == "idle"))
            })
            .collect();
        let stale = seen.iter().any(|(id, n, idle)| {
            r.runs.iter().any(|x| {
                x.id == *id
                    && (x.context_now != Some(*n) || (*idle && x.context_at_start.is_none()))
            })
        });
        if !stale {
            return r;
        }
        // Into `context.json`, not the registry: a registry change makes the next list a full one,
        // and a working agent's figure changes all the time.
        let Ok(_lock) = self.lock() else {
            return r;
        };
        let mut r = r;
        for (id, n, idle) in &seen {
            if let Some(x) = r.runs.iter_mut().find(|x| x.id == *id) {
                x.context_now = Some(*n);
                if *idle {
                    x.context_at_start.get_or_insert(*n);
                }
            }
        }
        let mut contexts = self.contexts();
        // Runs that ended are forgotten; a figure a registry from before held is carried over.
        contexts.retain(|id, _| r.runs.iter().any(|x| x.id == *id));
        for x in &r.runs {
            let known = x.context_now.is_some() || x.context_at_start.is_some();
            if seen.iter().any(|(id, ..)| *id == x.id) || (known && !contexts.contains_key(&x.id)) {
                let figures = crate::RunContext {
                    at_start: x.context_at_start,
                    now: x.context_now,
                };
                contexts.insert(x.id.clone(), figures);
            }
        }
        let _ = self.save_contexts(&contexts);
        r
    }
    /// Live panes, or None when no server owns this state (after a reboot).
    fn live_panes(&self, r: &Registry) -> Option<Vec<crate::Pane>> {
        self.snapshot_panes(&r.server_instance).ok()
    }
    /// Fill in native conversation IDs for running profiles that have none yet.
    fn discover(&self) -> Result<(Registry, Option<Vec<crate::Pane>>)> {
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        crate::with_contexts(&mut r, &self.contexts());
        let root = codex_root();
        let panes = self.live_panes(&r);
        let mut changed = false;
        for i in 0..r.agents.len() {
            let a = &r.agents[i];
            if a.conversation.is_some()
                || !matches!(harness(&a.argv), "codex" | "kimi")
                || is_agent_on(&a.argv)
            {
                continue;
            }
            let Some(run) = r.runs.iter().find(|x| x.agent_id == a.id) else {
                continue;
            };
            if !Self::pane_of(&r, a, panes.as_deref()).is_some_and(|p| !p.dead) {
                continue;
            }
            if harness(&a.argv) == "kimi" {
                if let Some(id) = discover_kimi(&r, a, run) {
                    self.audit("kimi_conversation", &run.id, &json!({
                        "source":"native index by cwd and directory creation time",
                        "conversation":id, "root":kimi_root(&a.argv), "run_started_at":run.started_at
                    }).to_string())?;
                    r.agents[i].set_conversation(Some(id));
                    changed = true;
                }
                continue;
            }
            if let Some(rollout) = discover_codex(&r, a, run, &root) {
                self.audit(
                    "codex_conversation",
                    &run.id,
                    &json!({
                        "source": "cwd/time fallback", "conversation": rollout.id,
                        "path": rollout.path, "cwd": rollout.cwd, "run_started_at": run.started_at,
                        "created_at": rollout.creation.map(|v| v.0), "creation_source": rollout.creation.map(|v| v.1),
                        "creation_precision": "seconds", "path_identity": "held file device/inode rechecked",
                    })
                    .to_string(),
                )?;
                r.agents[i].set_conversation(Some(rollout.id));
                changed = true;
            }
        }
        if changed {
            self.save(&r)?;
        }
        Ok((r, panes))
    }
    pub(crate) fn session_observations(&self, r: &Registry) -> Result<Vec<Value>> {
        let panes = self.live_panes(r);
        let reading: Vec<_> = r
            .agents
            .iter()
            .filter_map(|a| {
                let p = Self::pane_of(r, a, panes.as_deref())?;
                (!p.dead).then_some((p.pane.as_str(), live_harness_pid(a, &p.pid)))
            })
            .collect();
        let (known, clients) = self.activities_and_clients(&reading);
        let signals = match clients {
            Some(clients) => self.session_signals_with_clients(r, &clients),
            None => self.session_signals(r),
        };
        let mut paths = HashMap::new();
        r.agents
            .iter()
            .map(|a| {
                let view = self.view(r, a, panes.as_deref(), &known, &signals, &mut paths);
                self.observe_answer(&view, None)?;
                Ok(view)
            })
            .collect()
    }
    pub fn session_list(&self) -> Result<Vec<Value>> {
        self.session_rows(false)
    }
    /// `session_list` with `quiet_secs` (seconds since the screen last printed) on each row that has a pane.
    pub fn session_list_quiet(&self) -> Result<Vec<Value>> {
        self.session_rows(true)
    }
    fn session_rows(&self, with_quiet: bool) -> Result<Vec<Value>> {
        let (r, panes) = self.discover()?;
        let reading: Vec<_> = r
            .agents
            .iter()
            .filter_map(|a| {
                let p = Self::pane_of(&r, a, panes.as_deref())?;
                (!p.dead).then_some((p.pane.as_str(), live_harness_pid(a, &p.pid)))
            })
            .collect();
        let (known, clients) = self.activities_and_clients(&reading);
        let r = self.record_context(r, panes.as_deref(), &known);
        let signals = match clients {
            Some(clients) => self.session_signals_with_clients(&r, &clients),
            None => self.session_signals(&r),
        };
        // Kept tell messages go in once a session reads idle; its status here is the one before.
        let mut paths = HashMap::new();
        let quiet = if with_quiet {
            self.pane_quiet()
        } else {
            HashMap::new()
        };
        r.agents
            .iter()
            .map(|a| {
                let mut v = self.view(&r, a, panes.as_deref(), &known, &signals, &mut paths);
                crate::tellq::after_read(self, &mut v);
                if let Some(q) = v["pane"].as_str().and_then(|p| quiet.get(p)) {
                    v["quiet_secs"] = json!(q);
                }
                self.observe_answer(&v, None)?;
                Ok(v)
            })
            .collect()
    }
    /// Seconds since each pane last printed, by pane ID (tmux's `window_activity`).
    pub(crate) fn pane_quiet(&self) -> HashMap<String, u64> {
        let at = crate::now();
        self.tm(&["list-panes", "-a", "-F", "#{pane_id} #{window_activity}"])
            .map(|out| {
                out.lines()
                    .filter_map(|l| {
                        let (pane, t) = l.split_once(' ')?;
                        Some((pane.to_string(), at.saturating_sub(t.parse().ok()?)))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
    pub fn session_get(&self, name: &str) -> Result<Value> {
        let (r, panes) = self.discover()?;
        let a = self.by_name(&r, name)?;
        let reading: Vec<_> = Self::pane_of(&r, a, panes.as_deref())
            .filter(|p| !p.dead)
            .map(|p| (p.pane.as_str(), live_harness_pid(a, &p.pid)))
            .into_iter()
            .collect();
        let known = self.activities(&reading);
        let r = self.record_context(r.clone(), panes.as_deref(), &known);
        let a = self.by_name(&r, name)?;
        let view = self.view(
            &r,
            a,
            panes.as_deref(),
            &known,
            &self.session_signals(&r),
            &mut HashMap::new(),
        );
        self.observe_answer(&view, None)?;
        Ok(view)
    }
    pub fn session_explain(&self, name: &str) -> Result<Value> {
        let mut result = self.status_explain(name)?;
        let view = self.session_get(name)?;
        for key in [
            "running_build",
            "installed_build",
            "stale",
            "protected",
            "swap_blockers",
        ] {
            result[key] = view[key].clone();
        }
        Ok(result)
    }
    fn status_explain(&self, name: &str) -> Result<Value> {
        let (r, panes) = self.discover()?;
        let a = self.by_name(&r, name)?;
        let pane = Self::pane_of(&r, a, panes.as_deref());
        let run = r.runs.iter().find(|x| x.agent_id == a.id);
        let reason = match (run, pane) {
            (None, _) => "stopped: no run",
            (Some(_), None) => "lost: no matching live pane",
            (_, Some(p)) if p.dead => "exited: pane is dead",
            (Some(run), Some(p))
                if crate::check_identity(run, p).is_err()
                    || crate::process_start_cached(&p.pid).as_deref()
                        != Some(run.process_start.as_str()) =>
            {
                "unknown: process identity changed"
            }
            (Some(run), Some(p)) => {
                let title = self
                    .tm(&["display-message", "-p", "-t", &p.pane, "#{pane_title}"])
                    .unwrap_or_default();
                let mut result = match self.tm(&["capture-pane", "-p", "-e", "-t", &p.pane]) {
                    Ok(raw) => serde_json::to_value(activity_reason(
                        live_harness_pid(a, &p.pid),
                        &crate::composing::without_draft(live_harness_pid(a, &p.pid), &raw),
                        &title,
                    ))?,
                    Err(e) => {
                        json!({"status":"unknown","rule":format!("capture failed: {e}"),"row":null,"text":null,"considered_rows":[],"pane_title":title})
                    }
                };
                let status = match result["status"].as_str() {
                    Some("idle") => "idle",
                    Some("working") => "working",
                    Some("starting") => "starting",
                    Some("blocked") => "blocked",
                    _ => "unknown",
                };
                let decision = self.harness_status(&run.id, status, &self.session_signals(&r));
                result["source"] = json!(decision.source);
                result["status"] = json!(decision.status);
                if let Some(event) = decision.event {
                    result["rule"] = json!(format!("Claude hook: {event}"));
                    result["row"] = Value::Null;
                    result["text"] = Value::Null;
                }
                return Ok(result);
            }
        };
        Ok(
            json!({"status":reason.split(':').next(),"rule":reason,"source":"lifecycle",
            "row":null,"text":null,"considered_rows":[],"pane_title":null}),
        )
    }
    /// Explicit only: no installer, force flag, new conversation or fallback build.
    pub fn session_refresh(&self, name: &str) -> Result<Value> {
        // A caller that did not name itself (the CLI) is named here, as every other change is.
        let _acting = crate::action::Acting::caller_if_none(self);
        let (receipt, _) = self.refresh_with(name, &|_, _, _| Ok(()), Value::Null)?;
        ensure!(
            receipt["outcome"] == "refreshed",
            "refresh_failed: {receipt}"
        );
        Ok(receipt)
    }
    /// The receipt, and whether the old run was stopped for it (a refusal before the stop, also
    /// inside the restart, leaves it running). `check` runs under the registry lock with the
    /// session as it was read just before; an error there refuses before any stop.
    pub(crate) fn refresh_with(
        &self,
        name: &str,
        check: &dyn Fn(&Registry, &Agent, &Value) -> Result<()>,
        trigger: Value,
    ) -> Result<(Value, bool)> {
        // One action at a time on the session, from the first reading to the swap.
        let _op = self.op_lock(&self.by_name(&self.registry()?, name)?.id.clone())?;
        // A delivery to this session holds its queue lock from taking a message out of the queue
        // until its outcome, and any cleanup record, is written: between those the queue reads
        // empty while a refused paste may still sit in the composer. Take the lock without
        // waiting, before the registry as delivery does, and keep it until the swap is done (the new
        // run's own first delivery follows it).
        let delivery = crate::tellq::queue_lock(&self.state, name).with_context(|| {
            // The specific hold, when there is one (a reader that has just scheduled a delivery
            // holds the lock for a moment, with the message it carries still queued).
            let run = self.registry().ok().and_then(|r| {
                let agent = self.by_name(&r, name).ok()?;
                r.runs.iter().find(|run| run.agent_id == agent.id).map(|run| run.id.clone())
            });
            let holds = crate::tellq::hold_line(&self.state, name, run.as_deref())
                .ok()
                .flatten()
                .map(|line| {
                    format!(" ({})", line.split("; `pctl session get").next().unwrap_or_default())
                })
                .unwrap_or_default();
            format!(
                "refresh_refused: tell_pending_or_unresolved: a tell delivery to {name} is in progress{holds}; `pctl session get {name}` lists its holds; try again when it has ended"
            )
        })?;
        let mut before = self.session_get(name)?;
        self.refresh_allowed(&before)?;
        // Before the lock below: checking the saved conversation takes that lock itself when it
        // has to adopt or drop one. Only the conversation it adopted changes what is expected;
        // the run stays the one seen, so a run started meanwhile is refused as stale, not stopped.
        let a = self.by_name(&self.registry()?, name)?.clone();
        if let Some(adopted) = self.fresh_or_known(&a, false)? {
            before["conversation"] = json!(adopted);
        }
        let expected = before["run_id"].as_str().context("no current run")?;
        let mut receipt = json!({"name":name, "before":before, "after":null, "outcome":"checking",
            "actor":crate::action::current_actor()});
        // A sweep records what produced it: the observer, its process and the policy that fired.
        if !trigger.is_null() {
            receipt["trigger"] = trigger;
        }
        let started = (|| -> Result<Run> {
            let _lock = self.lock()?;
            let mut r = self.registry()?;
            let a = self.by_name(&r, name)?.clone();
            let run = r
                .runs
                .iter()
                .find(|r| r.agent_id == a.id)
                .context("no current run")?;
            ensure!(run.id == expected, "stale_run: run changed during refresh");
            ensure!(
                a.conversation
                    == receipt["before"]["conversation"]
                        .as_str()
                        .map(str::to_string),
                "conversation changed during refresh"
            );
            check(&r, &a, &receipt["before"])?;
            receipt["outcome"] = json!("prepared");
            self.refresh_receipt(&receipt)?;
            self.restart_locked(
                &_lock,
                &mut r,
                &a.id,
                expected,
                Some(&serde_json::from_value::<crate::build::Build>(
                    receipt["before"]["installed_build"].clone(),
                )?),
                false,
                false,
            )
        })();
        drop(delivery);
        let stopped = self
            .registry()?
            .runs
            .iter()
            .find(|r| r.agent_id == a.id)
            .is_none_or(|r| r.id != expected);
        let outcome = started.and_then(|run| self.settled_session(name, &run));
        receipt["after"] = self.session_get(name).unwrap_or(Value::Null);
        match &outcome {
            Ok(after) => {
                receipt["outcome"] = json!("refreshed");
                if after["conversation"] != receipt["before"]["conversation"]
                    || after["running_build"] != receipt["before"]["installed_build"]
                {
                    receipt["outcome"] = json!("verification_failed");
                }
            }
            Err(e) => {
                receipt["outcome"] = json!("failed");
                receipt["error"] = json!(format!("{e:#}"));
            }
        }
        self.refresh_receipt(&receipt)?;
        Ok((receipt, stopped))
    }
    pub(crate) fn check_refresh_locked(
        &self,
        r: &Registry,
        agent: &str,
        expected: &str,
        required: &crate::build::Build,
    ) -> Result<()> {
        let a = r
            .agents
            .iter()
            .find(|a| a.id == agent)
            .context("agent not found")?;
        self.guard(r, agent, expected, true)?;
        let panes = self.live_panes(r);
        let view = self.view(
            r,
            a,
            panes.as_deref(),
            &HashMap::new(),
            &self.session_signals(r),
            &mut HashMap::new(),
        );
        self.observe_answer(&view, None)?;
        self.refresh_allowed(&view)?;
        let run = r
            .runs
            .iter()
            .find(|run| run.agent_id == agent && run.id == expected)
            .context("no current run")?;
        ensure!(
            !self.backend().raw_client_sessions()?.contains(&run.session),
            "refresh_refused: raw_client_attached"
        );
        ensure!(
            view["installed_build"] == serde_json::to_value(required)?,
            "installed build changed; old run kept"
        );
        Ok(())
    }
    fn refresh_allowed(&self, view: &Value) -> Result<()> {
        let blockers = view["swap_blockers"]
            .as_array()
            .context("missing refresh evidence")?;
        if blockers
            .iter()
            .filter_map(Value::as_str)
            .any(|b| b.starts_with("pane_has_other_work:") || b.starts_with("pane_work_unknown:"))
        {
            bail!(
                "refresh_refused: {}; refresh never forces pane work; use session restart {} --force for a deliberate override",
                json!(blockers),
                view["name"].as_str().unwrap_or("NAME")
            );
        }
        ensure!(blockers.is_empty(), "refresh_refused: {}", json!(blockers));
        ensure!(view["composing"] == false, "refresh_refused: composing");
        let name = view["name"].as_str().context("missing session name")?;
        let run = view["run_id"].as_str();
        let queue = crate::tellq::observation(&self.state, name, run)?;
        if queue["pending"] != 0 || queue["unresolved"] != false {
            // The facts `session get` shows (`tell_queue`, `tell_mixed`, `tell_holds`), by name.
            let line = crate::tellq::hold_line(&self.state, name, run)?
                .unwrap_or_else(|| format!("tell files for {name} changed while reading"));
            bail!("refresh_refused: tell_pending_or_unresolved: {line}");
        }
        Ok(())
    }
    fn refresh_receipt(&self, value: &Value) -> Result<()> {
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.state.join("refresh.jsonl"))?;
        fs2::FileExt::try_lock_exclusive(&file)
            .context("refresh receipt log busy; inspect the session before retrying")?;
        let mut entry = value.clone();
        if let Some(error) = value["error"].as_str() {
            // Screen tails are for the caller, not the persistent metadata receipt.
            entry["error"] = json!(error.split("; last screen lines:").next().unwrap_or(error));
        }
        file.write_all(format!("{entry}\n").as_bytes())?;
        file.sync_data()?;
        Ok(())
    }
    pub fn session_protect(&self, name: &str, off: bool) -> Result<Value> {
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        let id = self.by_name(&r, name)?.id.clone();
        let a = r
            .agents
            .iter_mut()
            .find(|a| a.id == id)
            .context("agent not found")?;
        a.protected = !off;
        if let Some(run) = r.runs.iter().find(|run| run.agent_id == id) {
            self.refresh_event_locked(&r, &id, &run.id, "protection")?;
        }
        self.save(&r)?;
        Ok(json!({"name":name,"protected":!off}))
    }
    /// The pane's output generation now (tmux counts its program's output) for run `expected`.
    pub(crate) fn output_generation(&self, name: &str, expected: &str) -> Option<u64> {
        let (_, run) = self.current(name).ok()?;
        if run.id != expected {
            return None;
        }
        self.tm(&[
            "display-message",
            "-p",
            "-t",
            &run.pane,
            "#{pane_output_generation}",
        ])
        .ok()?
        .trim()
        .parse()
        .ok()
    }
    fn current(&self, name: &str) -> Result<(Agent, Run)> {
        let r = self.registry()?;
        let a = self.by_name(&r, name)?.clone();
        let run = r
            .runs
            .iter()
            .find(|x| x.agent_id == a.id)
            .cloned()
            .with_context(|| format!("stopped: {name} has no run"))?;
        Ok((a, run))
    }
    /// Paste text (bracketed, so newlines stay inside one prompt) and press Enter.
    /// A prompt from an agent (the CLI, `tell`, a job): refused for a shell with no agent in its
    /// foreground, since text typed into a shell runs as commands.
    pub fn session_prompt(&self, name: &str, text: &str) -> Result<Value> {
        self.session_prompt_for_run(name, None, text)
    }
    /// A prompt a person sent (the phone, with `--allow-shell`): the shell is the person's own.
    pub fn session_prompt_person(&self, name: &str, text: &str) -> Result<Value> {
        self.session_prompt_person_for_run(name, None, text)
    }
    pub(crate) fn session_prompt_person_for_run(
        &self,
        name: &str,
        expected: Option<&str>,
        text: &str,
    ) -> Result<Value> {
        self.prompt_checked(name, expected, text, false, false, false, false, None)
    }
    pub(crate) fn session_prompt_for_run(
        &self,
        name: &str,
        expected: Option<&str>,
        text: &str,
    ) -> Result<Value> {
        self.prompt_checked(name, expected, text, true, false, false, false, None)
    }
    pub(crate) fn session_prompt_with_origin(
        &self,
        name: &str,
        text: &str,
        origin: &crate::tell::LogOrigin,
    ) -> Result<Value> {
        self.prompt_checked(name, None, text, true, false, false, false, Some(origin))
    }
    // shortcut: the bare-shell rule lives here and in `session_keys_checked` until the input family
    // moves into `do_action`, where the actor decides it.
    #[allow(
        clippy::too_many_arguments,
        reason = "first-turn tracking, start-packet policy and provenance are independent inputs"
    )]
    fn prompt_checked(
        &self,
        name: &str,
        expected: Option<&str>,
        text: &str,
        from_agent: bool,
        first_turn: bool,
        start_packet: bool,
        resume_first: bool,
        origin: Option<&crate::tell::LogOrigin>,
    ) -> Result<Value> {
        if from_agent && let Ok((a, run)) = self.current(name) {
            ensure!(
                !is_shell(&a.argv) || !live_harness_pid(&a, &run.pid).is_empty(),
                "no_agent: {name} runs a shell; no agent to tell"
            );
        }
        ensure!(!text.trim().is_empty(), "empty prompt");
        ensure!(
            text.len() <= 65536,
            "prompt exceeds 64 KiB; send a file path instead"
        );
        ensure!(!text.contains('\0'), "prompt contains NUL");
        if expected.is_none() && crate::tellq::is_notice(text) {
            return crate::tellq::enqueue_notice(self, name, text, origin);
        }
        let view = self.session_get(name)?;
        ensure!(
            expected.is_none_or(|run| view["run_id"] == run),
            "stale_run: recipient changed"
        );
        ensure!(
            (start_packet
                && from_agent
                && self
                    .current(name)
                    .is_ok_and(|(a, _)| harness(&a.argv) == "claude"))
                || view["harness"] == "hermes"
                || view["status"] != "blocked",
            "blocked: {name} is waiting for a human decision; not typing into it"
        );
        let (agent, run) = self.current(name)?;
        let r = self.registry()?;
        self.guard(&r, &agent.id, &run.id, true)?;
        ensure_terminal_input(&r, &agent.id)?;
        crate::tellq::submit(self, name, text, &view, first_turn, resume_first, origin)
    }
    /// Queue owns serialization. Recheck the current editor immediately before the paste.
    pub(crate) fn session_prompt_send(
        &self,
        name: &str,
        expected: &str,
        text: &str,
        idle_only: bool,
        first_turn: bool,
        resume_first: bool,
    ) -> Result<PromptSend> {
        // tmux maps LF to CR; normalize first so CRLF is not pasted as two native newlines.
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let text = normalized.as_str();
        let (a, run) = self.current(name)?;
        ensure!(run.id == expected, "stale_run: recipient changed");
        // The agent in front may have quit since the message was queued: nothing is typed into a shell.
        ensure!(
            !bare_shell_now(&a, &run),
            "no_agent: {name} runs a shell; no agent to tell"
        );
        let harness = live_harness_pid(&a, &run.pid);
        let known_editor = HARNESSES.contains(&harness);
        if !known_editor {
            self.audit(
                "terminal_input_guard",
                expected,
                "unavailable: no reliable composer reader; existing input path",
            )?;
        }
        let first_submission = if idle_only {
            None
        } else {
            match FirstSubmission::claude(&a, run.started_at, first_turn) {
                Ok(receipt) => receipt,
                Err(_) => return Ok(PromptSend::NotSent),
            }
        };
        for attempt in 0..if crate::tellq::is_notice(text) { 1 } else { 2 } {
            // Native commands also require stable idle samples before touching the composer.
            let mut status = None;
            for sample in 0..2 {
                if sample > 0 {
                    prompt_pause(if idle_only { 300 } else { 100 });
                }
                let _lock = self.lock()?;
                let r = self.registry()?;
                let (raw, title, input, native_blocked, revision) =
                    self.prompt_observation(&r, &a, expected)?;
                if known_editor && matches!(revision, Some(InputRevision::Unavailable)) {
                    self.audit(
                        "terminal_input_guard",
                        expected,
                        "unavailable: tmux output revision format; no input sent",
                    )?;
                    return Ok(PromptSend::NotSent);
                }
                let at = std::time::SystemTime::now().duration_since(UNIX_EPOCH)?;
                let recent = input.is_some_and(|last| crate::composing::recent(last, at));
                if harness == "hermes" && hermes_secret_prompt(&raw) {
                    return Ok(PromptSend::Held("hermes_ready"));
                }
                let current = activity(
                    harness,
                    &crate::composing::without_draft(harness, &raw),
                    &title,
                );
                if current == "blocked"
                    || native_blocked
                    || recent
                    || (idle_only && current != "idle")
                {
                    return Ok(if attempt == 0 || idle_only {
                        PromptSend::Held(if current == "blocked" || native_blocked {
                            "blocked"
                        } else {
                            "typing"
                        })
                    } else {
                        PromptSend::NotSent
                    });
                }
                if status.is_some_and(|prior| !same_turn(prior, current)) {
                    return Ok(if attempt == 0 {
                        PromptSend::Held("ready")
                    } else {
                        PromptSend::NotSent
                    });
                }
                status = Some(current);
                if current == "working" && interrupts_turn(harness) {
                    return Ok(if attempt == 0 {
                        PromptSend::Held("ready")
                    } else {
                        PromptSend::NotSent
                    });
                }
                let draft = crate::composing::draft(harness, &raw);
                if known_editor && draft.is_none() {
                    return Ok(if attempt == 0 {
                        PromptSend::Held("ready")
                    } else {
                        PromptSend::NotSent
                    });
                }
                if let Some(draft) = draft.filter(|s| !s.is_empty()) {
                    if harness == "hermes" && crate::composing::hermes_chip(&draft) {
                        return Ok(PromptSend::Held("typing"));
                    }
                    let ours = crate::tellq::typed(&self.state, name, expected, input);
                    if let Some(text) = ours.filter(|text| {
                        crate::composing::own_fragment_for(
                            harness,
                            &draft,
                            text,
                            self.paste_owned(&a, expected, text, input, &draft)
                                .as_deref(),
                        )
                    }) {
                        // An interrupted sender can leave verified own residue. Clear it, never replay it.
                        let cleared = self.clear_typed(&r, &a, expected, &text)?;
                        return Ok(if attempt == 0 {
                            // This message has not been pasted. A veto on an older paste's
                            // cleanup must retain this intent, not report it as a failed send.
                            PromptSend::Held(if cleared { "ready" } else { "cleanup" })
                        } else {
                            PromptSend::NotSent
                        });
                    }
                    return Ok(if attempt == 0 {
                        PromptSend::Held("typing")
                    } else {
                        PromptSend::NotSent
                    });
                }
                if sample == 1 {
                    ensure_terminal_input(&r, &a.id)?;
                    ensure!(
                        !bare_shell_now(&a, &run),
                        "no_agent: {name} runs a shell; no agent to tell"
                    );
                    let paste = crate::tellq::record_typed(
                        &self.state,
                        name,
                        expected,
                        text,
                        input,
                        first_submission.is_some(),
                    )?;
                    // Hermes completes a trailing path before Enter, even rewriting the path.
                    // A space suppresses completion; native submission trims it before the model.
                    let transport = (harness == "hermes").then(|| format!("{text} "));
                    self.deliver_text(
                        &r,
                        &a.id,
                        expected,
                        transport.as_deref().unwrap_or(text).as_bytes(),
                        "session_prompt",
                        Some(&paste),
                    )?;
                }
            }
            // Let bracketed paste settle before Enter, including multiline Codex input. A loaded
            // host draws it later still (seen on a VM): look again while the box shows none of it.
            prompt_pause(300);
            let paste_ends = Instant::now()
                + if first_submission.is_some() || resume_first {
                    STARTUP_SETTLE
                } else {
                    PASTE_SETTLE
                };
            while Instant::now() < paste_ends {
                let r = self.registry()?;
                let (raw, title, input, blocked, revision) =
                    self.prompt_observation(&r, &a, expected)?;
                if activity(
                    harness,
                    &crate::composing::without_draft(harness, &raw),
                    &title,
                ) == "blocked"
                    && let Some(stamp) = revision.as_ref().and_then(InputRevision::stamp)
                {
                    crate::tellq::note_rejected_dialog(&self.state, name, expected, stamp)?;
                }
                if !known_editor
                    || blocked
                    || crate::tellq::typed(&self.state, name, expected, input).is_none()
                    || crate::composing::draft(harness, &raw)
                        .map_or(first_submission.is_none(), |d| !d.is_empty())
                {
                    break;
                }
                prompt_pause(100);
            }
            // Keys typed from this last look until pctl's Enter would be submitted with its text.
            // Start transport before taking the registry lock or the short input lease. Fleet
            // bursts must not spend that lease waiting for other sessions' client startups.
            let control = match known_editor
                .then(|| crate::control::InputConnection::new(self, &run.pane))
                .transpose()
            {
                Ok(control) => control,
                Err(error) => {
                    let _ = self.audit("terminal_input_guard", expected, &error.to_string());
                    // Startup sends no Enter. Let the queue's NotSent path retain the true
                    // receipt and perform its existing revision-guarded own-paste cleanup.
                    let reason = error.to_string();
                    let cause = reason.strip_prefix("not_sent: ").unwrap_or(&reason);
                    return Ok(PromptSend::NotSentBecause(format!(
                        "input control start failed: {cause}"
                    )));
                }
            };
            let final_lock = self.lock()?;
            let r = self.registry()?;
            let hold_id = crate::id();
            let prepared = if known_editor {
                match self.prepare_enter(&r, &a.id, expected, Some(&hold_id), control) {
                    Ok(target) => Some(target),
                    Err(error) if error.to_string().starts_with("not_sent") => {
                        let _ = self.clear_typed(&r, &a, expected, text);
                        return Ok(PromptSend::NotSent);
                    }
                    Err(error) => return Err(error),
                }
            } else {
                None
            };
            let mut held = InputHeld::with_id(self, &run.pane, hold_id)?;
            let mut next_lock = Some(final_lock);
            let mut guard_attempt = 0;
            loop {
                guard_attempt += 1;
                let _lock = match next_lock.take() {
                    Some(lock) => lock,
                    None => self.lock()?,
                };
                let r = self.registry()?;
                let (raw, title, input, native_blocked, revision) = match self
                    .prompt_observation_on(
                        &r,
                        &a,
                        expected,
                        prepared.as_ref().and_then(|target| target.control.as_ref()),
                    ) {
                    Ok(observed) => observed,
                    // A rejected server guard transmitted nothing, even if a replacement
                    // process prevents the next observation or cleanup.
                    Err(_) if guard_attempt > 1 => return Ok(PromptSend::NotSent),
                    Err(error) => return Err(error),
                };
                let current = activity(
                    harness,
                    &crate::composing::without_draft(harness, &raw),
                    &title,
                );
                let draft = crate::composing::draft(harness, &raw);
                if first_submission.is_some()
                    && draft.as_deref().is_some_and(crate::composing::opaque_paste)
                    && !crate::tellq::own_badge(
                        &self.state,
                        name,
                        expected,
                        text,
                        input,
                        self.paste_epoch(&a.id, expected)?,
                        draft.as_deref().unwrap_or_default(),
                    )
                {
                    return Ok(PromptSend::NotSent);
                }
                let ours = crate::tellq::typed(&self.state, name, expected, input).is_some();
                let at = std::time::SystemTime::now().duration_since(UNIX_EPOCH)?;
                if input.is_some_and(|last| crate::composing::recent(last, at)) || !ours {
                    return Ok(PromptSend::Mixed);
                }
                if known_editor && (current == "blocked" || native_blocked) {
                    if current == "blocked"
                        && let Some(stamp) = revision.as_ref().and_then(InputRevision::stamp)
                    {
                        crate::tellq::note_rejected_dialog(&self.state, name, expected, stamp)?;
                    }
                    if resume_first {
                        return Ok(PromptSend::AwaitingPaste);
                    }
                    // A real dialog may appear after paste. Erase only proven own text; never Enter.
                    if let Some(draft) = draft.as_ref().filter(|s| !s.is_empty()) {
                        if !crate::composing::own_fragment_for(
                            harness,
                            draft,
                            text,
                            self.paste_owned(&a, expected, text, input, draft)
                                .as_deref(),
                        ) {
                            return Ok(PromptSend::NotSent);
                        }
                        held.release();
                        let _ = self.clear_typed(&r, &a, expected, text);
                    }
                    return Ok(PromptSend::NotSent);
                }
                // A native composer can scroll out of view after paste; require it before Enter.
                if (!idle_only || current == "idle")
                    && (status.is_some_and(|prior| same_turn(prior, current)) || !known_editor)
                    && (if harness == "hermes" {
                        crate::composing::own_paste(
                            harness,
                            &raw,
                            text,
                            self.paste_owned(
                                &a,
                                expected,
                                text,
                                input,
                                draft.as_deref().unwrap_or(""),
                            )
                            .as_deref(),
                        )
                    } else {
                        !crate::composing::mixed(harness, &raw, text)
                    })
                    && draft.as_ref().map_or(!known_editor, |s| !s.is_empty())
                {
                    // The agent may have quit while the text sat at the prompt: no Enter into a shell, and
                    // the text is taken back.
                    if prepared.is_none() && bare_shell_now(&a, &run) {
                        held.release();
                        let _ = self.clear_typed(&r, &a, expected, text);
                        crate::tellq::forget_typed(&self.state, name)?;
                        bail!("no_agent: {name} runs a shell; no agent to tell");
                    }
                    if first_turn {
                        let _ = crate::tellq::arm_turn(
                            &self.state,
                            expected,
                            text,
                            current == "working",
                        );
                    }
                    if known_editor && revision.is_none() {
                        if guard_attempt < 8 {
                            continue;
                        }
                        return Ok(PromptSend::NotSent);
                    }
                    let sent = self.submit_line_locked(
                        &r,
                        &a.id,
                        expected,
                        Some(&held.id),
                        prepared.as_ref().zip(revision.as_ref()),
                    );
                    drop(_lock);
                    match sent {
                        // The hold was let go first (its timer): nothing sent; the record stays, so the
                        // text left in the box reads as pctl's.
                        Err(e) if e.to_string().starts_with("not_sent") => {
                            if guard_attempt < 8
                                && e.to_string().starts_with("not_sent: composer changed")
                            {
                                continue;
                            }
                            return Ok(PromptSend::NotSent);
                        }
                        other => other?,
                    }
                    // The Enter turned input on again, in its own step.
                    held.on = true;
                    drop(prepared);
                    if !known_editor {
                        crate::tellq::forget_typed(&self.state, name)?;
                        return Ok(PromptSend::Sent);
                    }
                    return self
                    .settle_submitted(&a, expected, text, first_submission.as_ref())
                    .context(
                        "outcome_unknown: Enter transmitted; check the recipient before resending",
                    )
                    .map(|sent| {
                        if sent {
                            PromptSend::Sent
                        } else {
                            PromptSend::OutcomeUnknown
                        }
                    });
                }
                if guard_attempt > 1 {
                    return Ok(PromptSend::NotSent);
                }
                if harness == "hermes" {
                    return Ok(
                        if draft.as_ref().is_some_and(|draft| {
                            !crate::composing::own_fragment_for(
                                harness,
                                draft,
                                text,
                                self.paste_owned(&a, expected, text, input, draft)
                                    .as_deref(),
                            )
                        }) {
                            PromptSend::Mixed
                        } else {
                            PromptSend::AwaitingPaste
                        },
                    );
                }
                match draft {
                    // A late paste can appear after this observation, so never paste it twice.
                    Some(draft) if draft.is_empty() => {
                        return Ok(if resume_first {
                            PromptSend::AwaitingPaste
                        } else {
                            PromptSend::NotSent
                        });
                    }
                    Some(draft) => {
                        if !crate::composing::own_fragment_for(
                            harness,
                            &draft,
                            text,
                            self.paste_owned(&a, expected, text, input, &draft)
                                .as_deref(),
                        ) {
                            return Ok(PromptSend::Mixed);
                        }
                        held.release();
                        if !self.clear_typed(&r, &a, expected, text)? {
                            return Ok(PromptSend::NotSent);
                        }
                        crate::tellq::forget_typed(&self.state, name)?;
                    }
                    None => {
                        return Ok(if resume_first {
                            PromptSend::AwaitingPaste
                        } else {
                            PromptSend::NotSent
                        });
                    }
                }
                break;
            }
        }
        Ok(PromptSend::NotSent)
    }
    /// The queue lock belongs to the caller; failed deliveries may only clear their own paste.
    pub(crate) fn resolve_own_delivery(&self, name: &str, expected: &str) -> Result<Option<bool>> {
        self.resolve_own_delivery_inner(name, expected, false)
    }
    pub(crate) fn startup_ownership_revoked(
        &self,
        name: &str,
        expected: &str,
        record: &Value,
    ) -> Result<bool> {
        let (a, run) = self.current(name)?;
        ensure!(run.id == expected, "stale_run: recipient changed");
        let _lock = self.lock()?;
        let r = self.registry()?;
        let (_, _, input, _, _) = self.prompt_observation(&r, &a, expected)?;
        Ok(record["person_input"] != json!(input)
            || record["paste_revision"].as_u64() != Some(self.paste_epoch(&a.id, expected)?))
    }
    /// Observe cleanup ownership once; never wait for paint, erase text, or submit a line.
    pub(crate) fn observe_own_cleanup(&self, name: &str, expected: &str) -> Result<Option<bool>> {
        self.resolve_own_delivery_inner(name, expected, true)
    }
    fn resolve_own_delivery_inner(
        &self,
        name: &str,
        expected: &str,
        observe_only: bool,
    ) -> Result<Option<bool>> {
        let (a, run) = self.current(name)?;
        if run.id != expected {
            return Ok(None);
        }
        let mut prior = None;
        let mut held = None;
        let paint_ends = Instant::now() + Duration::from_millis(2500);
        let mut sample = 0;
        while sample < 2 {
            if sample > 0 {
                prompt_pause(100);
                // As for a first send: keys typed from this last look to the Enter are dropped.
                held = Some(InputHeld::new(self, &run.pane)?);
            }
            let _lock = self.lock()?;
            let r = self.registry()?;
            // Before the screen: bytes the program reads after this look can only paint later.
            let unread = crate::tellq::cleanup_record(&self.state, name, expected)
                .and_then(|_| unread_input(self, &run.pane));
            let (raw, title, input, native_blocked, revision) =
                self.prompt_observation(&r, &a, expected)?;
            let Some(record) = crate::tellq::pending_own(&self.state, name, expected, input) else {
                if let Some(record) = crate::tellq::cleanup_record(&self.state, name, expected) {
                    crate::tellq::finish_cleanup(
                        &self.state,
                        name,
                        &record,
                        crate::tellq::CleanupResolution::OwnershipRevoked,
                    )?;
                    return Ok(Some(false));
                }
                return Ok(None);
            };
            let text = record["text"]
                .as_str()
                .context("own delivery text missing")?;
            if record["startup"] == true
                && record["paste_revision"].as_u64() != Some(self.paste_epoch(&a.id, expected)?)
            {
                return Ok(None);
            }
            let at = std::time::SystemTime::now().duration_since(UNIX_EPOCH)?;
            if self.live_harness(&a) == "hermes" && hermes_secret_prompt(&raw) {
                return Ok(None);
            }
            let current = activity(
                self.live_harness(&a),
                &crate::composing::without_draft(self.live_harness(&a), &raw),
                &title,
            );
            if current == "blocked"
                && let Some(stamp) = revision.as_ref().and_then(InputRevision::stamp)
            {
                crate::tellq::note_rejected_dialog(&self.state, name, expected, stamp)?;
                return Ok(None);
            }
            if native_blocked
                || (current == "working" && interrupts_turn(self.live_harness(&a)))
                || input.is_some_and(|t| crate::composing::recent(t, at))
                || !matches!(current, "idle" | "working")
                || prior.is_some_and(|v| v != current)
            {
                return Ok(None);
            }
            let draft = crate::composing::draft(self.live_harness(&a), &raw);
            if self.live_harness(&a) == "hermes"
                && draft
                    .as_ref()
                    .is_some_and(|d| crate::composing::hermes_chip(d))
            {
                return Ok(None);
            }
            let cleanup_only = record["state"] == "cleanup_only";
            let closed_dialog = revision
                .as_ref()
                .is_some_and(|revision| revision.follows_dialog(&record));
            if cleanup_only
                && draft.as_deref() == Some("")
                && (crate::tellq::CleanupOrigin::from_record(&record).permits_empty_composer()
                    || closed_dialog)
            {
                // A visible post-paste dialog must give way to two ordinary empty composers.
                // Empty frames without that transition still cannot retire an unpainted paste.
                if closed_dialog && sample == 0 {
                    if observe_only {
                        return Ok(None);
                    }
                    prior = Some(current);
                    sample += 1;
                    continue;
                }
                crate::tellq::finish_cleanup(
                    &self.state,
                    name,
                    &record,
                    crate::tellq::CleanupResolution::EmptyComposer,
                )?;
                return Ok(Some(false));
            }
            if cleanup_only
                && draft.as_deref() == Some("")
                && crate::tellq::unpainted_paste_gone(
                    &record,
                    unread,
                    revision
                        .as_ref()
                        .and_then(InputRevision::stamp)
                        .map(|s| s[0]),
                    PASTE_SETTLE,
                )
            {
                crate::tellq::finish_cleanup(
                    &self.state,
                    name,
                    &record,
                    crate::tellq::CleanupResolution::EmptyComposer,
                )?;
                return Ok(Some(false));
            }
            if observe_only {
                return Ok(None);
            }
            // An unsubmitted paste may already be in the editor behind the old empty frame.
            // Wait for positive own text; an empty NotSent/Unknown frame never resolves ownership.
            if sample == 0
                && cleanup_only
                && draft.as_deref() == Some("")
                && Instant::now() < paint_ends
            {
                drop(_lock);
                prompt_pause(100);
                continue;
            }
            let paste_revision = self.paste_epoch(&a.id, expected)?;
            if !draft.is_some_and(|draft| {
                if cleanup_only {
                    (self.live_harness(&a) == "hermes"
                        && crate::tellq::hermes_cleanup_owned(
                            &self.state,
                            name,
                            expected,
                            input,
                            paste_revision,
                            &draft,
                        ))
                        || crate::composing::own_fragment_for(
                            self.live_harness(&a),
                            &draft,
                            text,
                            self.paste_owned(&a, expected, text, input, &draft)
                                .as_deref(),
                        )
                } else {
                    crate::composing::own_paste(
                        self.live_harness(&a),
                        &raw,
                        text,
                        self.paste_owned(&a, expected, text, input, &draft)
                            .as_deref(),
                    )
                }
            }) {
                return Ok(None);
            }
            prior = Some(current);
            if sample == 1 {
                ensure_terminal_input(&r, &a.id)?;
                if cleanup_only {
                    held.as_mut()
                        .expect("second observation holds input")
                        .release();
                    let cleared = self.clear_typed(&r, &a, expected, text)?;
                    if cleared {
                        crate::tellq::finish_cleanup(
                            &self.state,
                            name,
                            &record,
                            crate::tellq::CleanupResolution::ClearedFailedDelivery,
                        )?;
                    }
                    self.audit(
                        "failed_delivery_cleanup",
                        expected,
                        if cleared {
                            "owned paste cleared; original outcome unchanged"
                        } else {
                            "unconfirmed; ownership retained"
                        },
                    )?;
                    return Ok(Some(cleared));
                }
                let receipt =
                    FirstSubmission::claude(&a, run.started_at, record["extended"] == true)?;
                if !crate::tellq::claim_own(&self.state, name, &record)? {
                    return Ok(None);
                }
                if record["startup"] == true && record["first_turn"] != false {
                    let _ =
                        crate::tellq::arm_turn(&self.state, expected, text, current == "working");
                }
                // An Enter that went lets the hold go itself; any other end, the guard does.
                let hold = held.as_ref().map(|h| h.id.as_str());
                let observation = (|| -> Result<_> {
                    let control = crate::control::InputConnection::new(self, &run.pane)?;
                    let prepared = self.prepare_enter(&r, &a.id, expected, hold, Some(control))?;
                    let observed =
                        self.prompt_observation_on(&r, &a, expected, prepared.control.as_ref())?;
                    Ok((prepared, observed))
                })();
                let (prepared, (raw, title, input, blocked, revision)) = match observation {
                    Ok(observed) => observed,
                    Err(_) => {
                        // Preparation and observation cannot transmit Enter. Retire the claim
                        // before any failed cleanup can turn that fact into an unknown receipt.
                        drop(_lock);
                        drop(held);
                        let _ = crate::tellq::cleanup_failed(
                            self,
                            name,
                            expected,
                            text,
                            crate::tellq::CleanupOrigin::NotSent,
                        );
                        return Ok(Some(false));
                    }
                };
                let still_ours = crate::tellq::typed(&self.state, name, expected, input).as_deref()
                    == Some(text)
                    && crate::composing::draft(self.live_harness(&a), &raw)
                        .is_some_and(|draft| crate::composing::exact_own(&draft, text))
                    && !blocked
                    && same_turn(
                        current,
                        activity(
                            self.live_harness(&a),
                            &crate::composing::without_draft(self.live_harness(&a), &raw),
                            &title,
                        ),
                    );
                let submitted = match revision.as_ref().filter(|_| still_ours) {
                    Some(revision) => self.submit_line_locked(
                        &r,
                        &a.id,
                        expected,
                        hold,
                        Some((&prepared, revision)),
                    ),
                    None => Err(anyhow::anyhow!("not_sent: composer changed during capture")),
                };
                drop(_lock);
                if submitted
                    .as_ref()
                    .is_err_and(|e| e.to_string().starts_with("not_sent"))
                {
                    drop(held);
                    let _ = crate::tellq::cleanup_failed(
                        self,
                        name,
                        expected,
                        text,
                        crate::tellq::CleanupOrigin::NotSent,
                    );
                    return Ok(Some(false));
                }
                let outcome = submitted
                    .and_then(|_| self.settle_submitted(&a, expected, text, receipt.as_ref()));
                let sent = matches!(outcome, Ok(true));
                crate::tell::log_with_origin(
                    self,
                    "queue",
                    name,
                    if sent {
                        "resolved_own_delivery"
                    } else {
                        "own_delivery_outcome_unknown"
                    },
                    text.len(),
                    &crate::tell::LogOrigin::from_entry(&record),
                );
                crate::tellq::finish_own(&self.state, name, &record, sent)?;
                return outcome.map(Some);
            }
            sample += 1;
        }
        Ok(None)
    }
    /// Enter reaching tmux does not prove the editor consumed it. Keep ownership until a
    /// recognized empty composer; never replay a prompt whose submission is uncertain.
    fn settle_submitted(
        &self,
        a: &Agent,
        expected: &str,
        text: &str,
        receipt: Option<&FirstSubmission>,
    ) -> Result<bool> {
        let startup_ends = Instant::now() + STARTUP_SETTLE;
        let mut sample = 0;
        let mut receipt_ends = None;
        while sample < 11 || receipt_ends.is_some_and(|end| Instant::now() < end) {
            if sample > 0 {
                prompt_pause(100);
            }
            let _lock = self.lock()?;
            let r = self.registry()?;
            let (raw, title, input, native_blocked, _) =
                self.prompt_observation(&r, a, expected)?;
            if crate::tellq::typed(&self.state, &a.name, expected, input).is_none() {
                self.audit("prompt_acceptance", expected, "typed witness changed")?;
                return Ok(false);
            }
            let harness = self.live_harness(a);
            let current = activity(
                harness,
                &crate::composing::without_draft(harness, &raw),
                &title,
            );
            if native_blocked || current == "blocked" {
                self.audit("prompt_acceptance", expected, "recipient blocked")?;
                return Ok(false);
            }
            // The text waits in the box until startup ends; the looks start counting then.
            if current == "starting" && Instant::now() < startup_ends {
                drop(_lock);
                prompt_pause(100);
                continue;
            }
            sample += 1;
            if let Some(draft) = crate::composing::draft(harness, &raw) {
                if draft.is_empty() {
                    if receipt.is_none_or(|receipt| receipt.received(text)) {
                        crate::tellq::forget_typed(&self.state, &a.name)?;
                        return Ok(true);
                    }
                    receipt_ends.get_or_insert_with(|| Instant::now() + STARTUP_SETTLE);
                    continue;
                }
                receipt_ends = None;
                if !crate::composing::own_fragment_for(
                    harness,
                    &draft,
                    text,
                    self.paste_owned(a, expected, text, input, &draft)
                        .as_deref(),
                ) {
                    self.audit("prompt_acceptance", expected, "composer changed")?;
                    return Ok(false);
                }
                if sample == 11 {
                    // Cleanup takes another observation before erasing. An already empty box
                    // proves acceptance; a box emptied by our erase never does. Never replay Enter.
                    if matches!(
                        self.clear_typed_outcome(&r, a, expected, text)?,
                        TypedCleanup::EmptyBeforeErase
                    ) && receipt.is_none_or(|receipt| receipt.received(text))
                    {
                        crate::tellq::forget_typed(&self.state, &a.name)?;
                        return Ok(true);
                    }
                }
            }
        }
        self.audit("prompt_acceptance", expected, "composer did not empty")?;
        Ok(false)
    }
    fn paste_owned(
        &self,
        a: &Agent,
        run: &str,
        text: &str,
        input: Option<std::time::Duration>,
        actual: &str,
    ) -> Option<String> {
        if self.live_harness(a) != "hermes" {
            return None;
        }
        let observed = crate::tellq::acknowledged_composer(
            &self.state,
            &a.name,
            run,
            text,
            input,
            self.paste_epoch(&a.id, run).ok()?,
        )?;
        if observed != actual {
            let _ = crate::tellq::revoke_composer(&self.state, &a.name, run);
            return None;
        }
        Some(observed)
    }
    pub(crate) fn retire_hermes_paste(&self, name: &str, run: &str) {
        if self
            .current(name)
            .is_ok_and(|(a, current)| current.id == run && self.live_harness(&a) == "hermes")
        {
            let _ = crate::tellq::retire_hermes_composer(&self.state, name, run);
        }
    }
    pub(crate) fn pasted_hermes_composer(
        &self,
        r: &Registry,
        a: &Agent,
        run: &str,
    ) -> Result<Option<String>> {
        let ends = Instant::now() + Duration::from_millis(2500);
        let mut prior = None;
        while Instant::now() < ends {
            let (raw, _, _, blocked, _) = self.prompt_observation(r, a, run)?;
            if blocked || hermes_secret_prompt(&raw) {
                return Ok(None);
            }
            let draft = crate::composing::draft("hermes", &raw).filter(|d| !d.is_empty());
            if let Some(draft) = draft.as_ref().filter(|_| draft == prior) {
                return Ok(Some(draft.clone()));
            }
            prior = draft;
            prompt_pause(25);
        }
        Ok(None)
    }
    fn prompt_observation(
        &self,
        r: &Registry,
        a: &Agent,
        expected: &str,
    ) -> Result<PromptObservation> {
        self.prompt_observation_on(r, a, expected, None)
    }
    fn prompt_observation_on(
        &self,
        r: &Registry,
        a: &Agent,
        expected: &str,
        control: Option<&crate::control::InputConnection>,
    ) -> Result<PromptObservation> {
        let run = r
            .runs
            .iter()
            .find(|run| run.agent_id == a.id)
            .context("no current run")?;
        ensure!(run.id == expected, "stale_run: recipient changed");
        let mark = format!("pctl-prompt-{}", crate::id());
        let clients_mark = format!("\n{mark}-clients\n");
        let frame_mark = format!("\n{mark}-frame\n");
        let title_mark = format!("\n{mark}-title");
        let args = [
            "show-options",
            "-gq",
            "@pctl_instance",
            ";",
            "list-panes",
            "-a",
            "-F",
            crate::PANE_FORMAT,
            ";",
            "display-message",
            "-p",
            "-t",
            &run.pane,
            &format!("{mark}-clients"),
            ";",
            "list-clients",
            "-F",
            "#{pane_id}\t#{client_activity}\t#{client_control_mode}",
            ";",
            "display-message",
            "-p",
            "-t",
            &run.pane,
            &format!("{mark}-frame"),
            ";",
            "display-message",
            "-p",
            "-t",
            &run.pane,
            "#{pane_output_generation}:#{pane_width}:#{pane_height}:#{alternate_on}:#{pane_pid}",
            ";",
            "capture-pane",
            "-p",
            "-e",
            "-t",
            &run.pane,
            ";",
            "display-message",
            "-p",
            "-t",
            &run.pane,
            &format!(
                "{mark}-title#{{pane_output_generation}}:#{{pane_width}}:#{{pane_height}}:#{{alternate_on}}:#{{pane_pid}}"
            ),
            ";",
            "display-message",
            "-p",
            "-t",
            &run.pane,
            "#{pane_title}",
        ];
        let out = match control {
            Some(control) => control.tm(&args),
            None => self.tm(&args),
        }?;
        let (panes, rest) = out
            .split_once(&clients_mark)
            .context("missing prompt panes")?;
        let panes = crate::parse_snapshot_panes(panes, &run.server_instance)?;
        let pane = self.guard_panes(run, &panes, true)?;
        let (clients, rest) = rest
            .split_once(frame_mark.trim_start_matches('\n'))
            .context("missing prompt clients")?;
        let (raw, title) = rest
            .rsplit_once(&title_mark)
            .context("missing composer frame title")?;
        let (before, raw) = raw.split_once('\n').context("missing composer revision")?;
        let (after, title) = title
            .split_once('\n')
            .context("missing composer final revision")?;
        let revision = InputRevision::parse(
            before,
            after,
            crate::composing::guard_marker(self.live_harness(a), raw),
        );
        let signals = self.session_signals_with_clients(r, clients);
        let input = signals.people.get(expected).copied();
        Ok((
            // The title mark took the capture's last newline: put it back, so a blank bottom row
            // still counts (the pane's height reads in a capped box).
            format!("{raw}\n"),
            title.trim_end().into(),
            input,
            signals.blocks_auto_send(expected) || pane.in_mode || pane.synchronized,
            revision,
        ))
    }
    /// Recheck ownership under an input hold and erase only the observed text. No Enter.
    fn clear_typed(&self, r: &Registry, a: &Agent, expected: &str, text: &str) -> Result<bool> {
        Ok(matches!(
            self.clear_typed_outcome(r, a, expected, text)?,
            TypedCleanup::Cleared
        ))
    }
    fn clear_typed_outcome(
        &self,
        r: &Registry,
        a: &Agent,
        expected: &str,
        text: &str,
    ) -> Result<TypedCleanup> {
        ensure_terminal_input(r, &a.id)?;
        let pane = self.guard(r, &a.id, expected, true)?;
        ensure!(
            !pane.in_mode && !pane.synchronized,
            "pane input mode changed"
        );
        // Leave time for the existing three-second hold to release safely. Slow redraws and
        // successive visible fragments share one deadline rather than a fixed round count.
        let ends = Instant::now() + Duration::from_millis(2500);
        let held = InputHeld::new(self, &pane.pane)?;
        let Ok(front) = self.input_front(r, &a.id, &pane.pane) else {
            return Ok(TypedCleanup::Unchanged);
        };
        let mut previous: Option<String> = None;
        while Instant::now() < ends {
            // A native permission that arrived after our paste still vetoes Enter (callers),
            // but our verified own text is cleared, as hook_status_integration requires.
            let (raw, title, input, native_blocked, revision) =
                self.prompt_observation(r, a, expected)?;
            if activity(
                self.live_harness(a),
                &crate::composing::without_draft(self.live_harness(a), &raw),
                &title,
            ) == "blocked"
            {
                return Ok(TypedCleanup::Unchanged);
            }
            if crate::tellq::typed(&self.state, &a.name, expected, input).as_deref() != Some(text) {
                return Ok(TypedCleanup::Unchanged);
            }
            let Some(draft) = crate::composing::draft(self.live_harness(a), &raw) else {
                return Ok(TypedCleanup::Unchanged);
            };
            if draft.is_empty() && previous.is_none() && !native_blocked {
                return Ok(TypedCleanup::EmptyBeforeErase);
            }
            let Some(revision) = revision else {
                return Ok(TypedCleanup::Unchanged);
            };
            let at = std::time::SystemTime::now().duration_since(UNIX_EPOCH)?;
            if input.is_some_and(|last| crate::composing::recent(last, at))
                || (self.live_harness(a) == "hermes" && crate::composing::hermes_chip(&draft))
            {
                return Ok(TypedCleanup::Unchanged);
            }
            let badge = crate::composing::opaque_paste(&draft);
            if badge
                && !crate::tellq::own_badge(
                    &self.state,
                    &a.name,
                    expected,
                    text,
                    input,
                    self.paste_epoch(&a.id, expected)?,
                    &draft,
                )
            {
                return Ok(TypedCleanup::Unchanged);
            }
            let owned = if self.live_harness(a) == "hermes" {
                crate::composing::exact_own(&draft, text)
                    && (self.paste_owned(a, expected, text, input, &draft).is_some()
                        || crate::tellq::hermes_cleanup_owned(
                            &self.state,
                            &a.name,
                            expected,
                            input,
                            self.paste_epoch(&a.id, expected)?,
                            &draft,
                        ))
            } else {
                // A trimmed trailing space can leave the beginning of the previous own capture.
                crate::composing::own_fragment_for(self.live_harness(a), &draft, text, None)
                    || previous.as_ref().is_some_and(|own| {
                        crate::composing::own_fragment_for(self.live_harness(a), &draft, own, None)
                    })
            };
            if !owned {
                return Ok(TypedCleanup::Unchanged);
            }
            let p = &pane.pane;
            let count = if badge {
                1
            } else if self.live_harness(a) == "hermes" && crate::composing::exact_own(&draft, text)
            {
                text.chars().count().saturating_add(1)
            } else {
                draft.chars().count().min(text.chars().count())
            };
            let sent = self.tm(&[
                "if-shell",
                "-F",
                "-t",
                p,
                &format!("#{{&&:#{{pane_input_off}},#{{&&:#{{==:#{{@pctl_hold}},{}}},#{{&&:{},#{{&&:{front},#{{==:#{{@pctl_run}},{expected}}}}}}}}}}}", held.id, revision.condition()),
                &format!("select-pane -e -t {p} ; send-keys -t {p} -N {count} BSpace ; select-pane -d -t {p}"),
                "display-message -p pctl-input-on",
            ])?;
            if sent.contains("pctl-input-on") {
                return Ok(TypedCleanup::Unchanged);
            }
            previous = Some(draft.clone());
            let mut changed = false;
            while Instant::now() < ends {
                std::thread::sleep(Duration::from_millis(100));
                if self.person_typing(r).contains(expected) {
                    return Ok(TypedCleanup::Unchanged);
                }
                let raw = self.tm(&["capture-pane", "-p", "-e", "-t", p])?;
                if let Some(now) = crate::composing::draft(self.live_harness(a), &raw) {
                    if now.is_empty() {
                        crate::tellq::forget_typed(&self.state, &a.name)?;
                        return Ok(TypedCleanup::Cleared);
                    }
                    if now != draft {
                        changed = true;
                        break;
                    }
                }
            }
            if !changed {
                return Ok(TypedCleanup::Unchanged);
            }
        }
        Ok(TypedCleanup::Unchanged)
    }

    /// Press named keys in the session's pane, in order. A blocked session is answered too (the
    /// CLI): a deliberate key on a dialog is what `session keys` is for, unlike pasted text. `web`:
    /// the phone, which may type into a shell only when it says so and leaves a blocked dialog to
    /// the person. Reached only through `action::do_action`.
    /// `seen` binds a choice or one raw key to the run, input count and visible frame. Under the
    /// input hold, a later redraw refuses the packet before any keys are sent.
    pub(crate) fn session_keys_checked(
        &self,
        name: &str,
        keys: &[String],
        web: Option<bool>,
        seen: Option<&Shown>,
    ) -> Result<Value> {
        ensure!(!keys.is_empty(), "no keys given");
        ensure!(keys.len() <= 32, "at most 32 keys per call");
        let mut send = Vec::with_capacity(keys.len());
        let mut review = false;
        // The visible screen, read only when a key needs it.
        let dialog = if keys.iter().any(|k| k == "r" || k == "f") {
            Some(self.session_read_raw(name, None)?)
        } else {
            None
        };
        for key in keys {
            let Some(named) = (if web.is_some() && key == "C-c" {
                Some("C-c")
            } else if dialog.as_deref().is_some_and(|s| lock_dialog_key(key, s)) {
                Some(key.as_str())
            } else {
                key_name(key)
            }) else {
                bail!("unsupported key {key:?}; allowed: {}", allowed_keys());
            };
            send.push(named.to_owned());
        }
        let before = self.session_get(name)?["status"].clone();
        let (a, run) = self.current(name)?;
        // Enter on an input box that holds only the harness's suggested prompt would send that
        // suggestion as if the person had written it.
        if before != "blocked" && send.iter().any(|k| k == "Enter") {
            // The visible screen only: an old suggestion in the scrollback is not the input box.
            let screen = self.session_read_raw(name, None)?;
            ensure!(
                !crate::composing::label_suggestion(live_harness_pid(&a, &run.pid), &screen)
                    .iter()
                    .any(|l| l.contains(crate::composing::SUGGESTION)),
                "suggestion_only: the input box holds only a prompt the harness suggested, which nobody typed; Enter would send it as the person's words. Send your own text with pctl session prompt or msg"
            );
        }
        {
            let _lock = self.lock()?;
            let r = self.registry()?;
            ensure_terminal_input(&r, &a.id)?;
            let pane = self.guard(&r, &a.id, &run.id, true)?;
            ensure!(!pane.in_mode, "pane is in copy/other mode");
            ensure!(
                !pane.synchronized,
                "synchronize-panes is enabled; input rejected"
            );
            let mut held = None;
            let mut navigation = None;
            if let Some(allow_shell) = web {
                ensure!(
                    allow_shell || !live_harness_pid(&a, &run.pid).is_empty(),
                    "shell input refused (requires --allow-shell)"
                );
                let raw = self.tm(&["capture-pane", "-p", "-e", "-t", &pane.pane])?;
                let allow_prompt = |raw: &str| -> Result<()> {
                    ensure!(
                        live_harness_pid(&a, &run.pid) != "hermes"
                            || (!hermes_secret_prompt(raw)
                                && !crate::composing::draft("hermes", raw)
                                    .is_some_and(|d| crate::composing::hermes_chip(&d))),
                        "answer_at_computer: Answer this at the computer."
                    );
                    Ok(())
                };
                allow_prompt(&raw)?;
                let waiting = |raw: &str| {
                    self.harness_status(
                        &run.id,
                        activity(live_harness_pid(&a, &run.pid), raw, ""),
                        &self.session_signals(&r),
                    )
                    .status
                        == "blocked"
                };
                let blocked = waiting(&raw);
                match seen {
                    None => ensure!(
                        !blocked,
                        "blocked: {name} is waiting for a human decision; not typing into it"
                    ),
                    Some(seen) => {
                        let stale = || {
                            format!(
                                "stale_dialog: the dialog on {name} changed since the page showed it; nothing typed"
                            )
                        };
                        ensure!(
                            seen.run == run.id
                                && seen.inputs == self.answer_revision(&a.id, &run.id)?,
                            stale()
                        );
                        // From the last look to the answer the pane drops the computer's keys, so an
                        // answer typed there in between cannot leave keys for the next prompt.
                        held = Some(InputHeld::new(self, &pane.pane)?);
                        // Joined as the page reads it (`session_read_raw`): a long choice wraps.
                        let (joined, columns) = self.answer_frame(&pane.pane)?;
                        allow_prompt(&joined)?;
                        if seen.screen {
                            ensure!(
                                blocked && same_answer_frame(&joined, &seen.text, columns),
                                stale()
                            );
                            ensure!(
                                send.len() == 1 && web_dialog_key(&send[0]),
                                "unsupported web key"
                            );
                        } else {
                            let now = blocked.then(|| screen_dialog(&joined)).flatten();
                            let now = now
                                .filter(|d| {
                                    d.text == seen.text && dialog_is_whole(&joined, d, columns)
                                })
                                .with_context(stale)?;
                            ensure!(
                                send.len() == 1 && now.choices.iter().any(|c| c.key == send[0]),
                                "not_a_choice: the dialog on {name} offers {}; nothing typed",
                                now.choices
                                    .iter()
                                    .map(|c| c.key.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            );
                            if let Some(choice) = now.choices.iter().find(|c| c.key == send[0]) {
                                send = choice.keys.clone();
                                review = !send.is_empty()
                                    && send.iter().all(|k| {
                                        matches!(k.as_str(), "Up" | "Down" | "Left" | "Right")
                                    });
                            }
                            if send.len() > 1
                                && send.last().is_some_and(|k| k == "Enter")
                                && send[..send.len() - 1]
                                    .iter()
                                    .all(|k| matches!(k.as_str(), "Up" | "Down" | "Left" | "Right"))
                            {
                                navigation = Some((keys[0].clone(), now));
                            }
                        }
                        // Input already queued in the harness can paint after the hold begins.
                        prompt_pause(75);
                        let (settled, settled_columns) = self.answer_frame(&pane.pane)?;
                        ensure!(
                            columns == settled_columns
                                && same_answer_frame(&joined, &settled, columns)
                                && waiting(&settled)
                                && seen.inputs == self.answer_revision(&a.id, &run.id)?,
                            stale()
                        );
                    }
                }
            }
            let delivered = send.clone();
            self.refresh_event_locked(&r, &a.id, &run.id, "input")?;
            if let Some((target, original)) = &navigation {
                let hold = held
                    .as_ref()
                    .context("dialog navigation requires an input hold")?;
                let p = &pane.pane;
                let arrows = send[..send.len() - 1]
                    .iter()
                    .map(|k| crate::shell_quote(k))
                    .collect::<Vec<_>>()
                    .join(" ");
                let moved = self.tm(&[
                    "if-shell",
                    "-F",
                    "-t",
                    p,
                    &format!(
                        "#{{&&:#{{pane_input_off}},#{{==:#{{@pctl_hold}},{}}}}}",
                        hold.id
                    ),
                    &format!(
                        "select-pane -e -t {p} ; send-keys -t {p} {arrows} ; select-pane -d -t {p}"
                    ),
                    "display-message -p pctl-busy",
                ]);
                ensure!(
                    !moved.as_ref().is_ok_and(|out| out.contains("pctl-busy")),
                    "busy: dialog input hold changed; no keys sent"
                );
                moved.context("outcome_unknown: navigation may have moved the cursor; Enter not sent; do not retry automatically")?;
                self.audit(
                    "session_keys_navigation",
                    &run.id,
                    &format!("navigation keys sent: {arrows}; Enter pending"),
                )
                .context("navigation keys sent; Enter not sent; audit failed")?;
                let mut confirmed = false;
                // Wait for the navigation's own paint, rather than assuming how fast a harness draws.
                for _ in 0..10 {
                    prompt_pause(25);
                    let (frame, columns) = self
                        .answer_frame(p)
                        .context("navigation keys sent; Enter not sent; cursor read failed")?;
                    if let Some(current) = screen_dialog(&frame)
                        && dialog_is_whole(&frame, &current, columns)
                    {
                        let same_menu = current.prompt == original.prompt
                            && current.active_tab == original.active_tab
                            && (current.prompt.is_some() || current.text == original.text)
                            && current
                                .choices
                                .iter()
                                .map(|c| (&c.key, &c.label))
                                .eq(original.choices.iter().map(|c| (&c.key, &c.label)));
                        confirmed = same_menu
                            && current
                                .choices
                                .iter()
                                .any(|c| c.key == *target && c.keys == ["Enter"]);
                        if confirmed {
                            break;
                        }
                    }
                }
                ensure!(
                    confirmed,
                    "stale_dialog: navigation keys sent; cursor may have moved; Enter not sent; nothing chosen; refresh before answering"
                );
                send = vec!["Enter".into()];
            }
            let keys = std::iter::once("send-keys")
                .chain(["-t", pane.pane.as_str()])
                .chain(send.iter().map(String::as_str))
                .map(crate::shell_quote)
                .collect::<Vec<_>>()
                .join(" ");
            // While a message holds the pane, tmux drops keys sent to it: refuse instead. Under our
            // own hold (an answer), it must still be ours; it is let go in the same step as the digit.
            let p = &pane.pane;
            let (gate, release) = match &held {
                Some(h) => (
                    format!(
                        "#{{&&:#{{pane_input_off}},#{{==:#{{@pctl_hold}},{}}}}}",
                        h.id
                    ),
                    format!("select-pane -e -t {p} ; set-option -p -t {p} -u @pctl_hold ; "),
                ),
                None => ("#{==:#{pane_input_off},0}".to_string(), String::new()),
            };
            let sent = self.tm(&[
                "if-shell",
                "-F",
                "-t",
                p,
                &gate,
                &format!("{release}{keys}"),
                "display-message -p pctl-busy",
            ]);
            ensure!(
                !sent.as_ref().is_ok_and(|out| out.contains("pctl-busy")),
                "{}",
                if navigation.is_some() {
                    format!(
                        "busy: pctl input hold changed on {name}; navigation keys sent; Enter not sent; refresh before answering"
                    )
                } else {
                    format!("busy: pctl is typing a message into {name}; no keys sent; try again")
                }
            );
            match sent {
                Ok(_) => self
                    .audit(
                        "session_keys",
                        &run.id,
                        &format!("keys sent: {}", delivered.join(" ")),
                    )
                    .context("keys delivered but audit failed; do not retry"),
                Err(error) => bail!("outcome_unknown; do not retry automatically: {error}"),
            }?;
        }
        let mut result = json!({"name": name, "run_id": run.id, "status_before": before, "was_blocked": before == "blocked", "keys": keys, "result": "delivered; acceptance unverified"});
        if review {
            result["review"] = json!(true);
        }
        Ok(result)
    }
    /// Poll until the status is one of `until` (default: not working), or, with `matched`, until
    /// that text shows on the screen `session_read` returns.
    pub fn session_wait(
        &self,
        name: &str,
        until: &[String],
        timeout: Duration,
        matched: Option<&str>,
    ) -> Result<Value> {
        let deadline = Instant::now() + timeout;
        loop {
            let mut v = self.session_get(name)?;
            if let Some(text) = matched {
                if self.session_read(name, 200)?.contains(text) {
                    v["matched"] = json!(text);
                    return Ok(v);
                }
                ensure!(
                    Instant::now() < deadline,
                    "timeout: {name} never showed {text:?}"
                );
            } else {
                let s = v["status"].as_str().unwrap_or("");
                let done = if until.is_empty() {
                    !matches!(s, "working" | "starting")
                } else {
                    until.iter().any(|u| u == s)
                };
                if done {
                    return Ok(v);
                }
                ensure!(Instant::now() < deadline, "timeout: {name} is still {s}");
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    fn answer_frame(&self, pane: &str) -> Result<(String, usize)> {
        let capture = |join: bool| -> Result<(String, usize)> {
            let mut args = vec![
                "display-message",
                "-p",
                "-t",
                pane,
                "#{pane_width}",
                ";",
                "capture-pane",
                "-p",
                "-e",
            ];
            if join {
                args.push("-J");
            }
            args.extend(["-t", pane]);
            let capture = self.tm(&args)?;
            let (columns, raw) = capture
                .split_once('\n')
                .context("missing pane width in answer capture")?;
            Ok((
                raw.to_owned(),
                columns
                    .trim()
                    .parse()
                    .context("invalid pane width in answer capture")?,
            ))
        };
        let joined = capture(true)?;
        if plain(&joined.0).contains("△ Permission required")
            && screen_dialog(&joined.0).is_none_or(|d| !dialog_is_whole(&joined.0, &d, joined.1))
        {
            let physical = capture(false)?;
            if let Some(dialog) = screen_dialog(&physical.0)
                && dialog.text.starts_with("△ Permission required\n")
                && dialog_is_whole(&physical.0, &dialog, physical.1)
            {
                return Ok(physical);
            }
        }
        Ok(joined)
    }
    pub(crate) fn session_answer_frame(&self, name: &str) -> Result<(String, usize)> {
        let (agent, run) = self.current(name)?;
        let registry = self.registry()?;
        let pane = self.guard(&registry, &agent.id, &run.id, true)?;
        self.answer_frame(&pane.pane)
    }
    /// The last `lines` lines of the session's screen and scrollback with their styles
    /// (`capture-pane -e`); `None`: the visible screen only.
    pub(crate) fn session_read_raw(&self, name: &str, lines: Option<usize>) -> Result<String> {
        let (_, run) = self.current(name)?;
        let r = self.registry()?;
        let panes = self
            .live_panes(&r)
            .context("lost: no server owns this state")?;
        let p = panes
            .iter()
            .find(|p| p.pane == run.pane && p.run == run.id)
            .context("lost: the run's pane is gone")?;
        let mut args = vec!["capture-pane", "-p", "-e", "-J", "-t", &p.pane];
        let start = lines.map(|n| format!("-{}", n.clamp(1, 2000)));
        if let Some(start) = &start {
            args.extend(["-S", start]);
        }
        self.tm(&args)
    }
    /// The last `lines` lines of the session's screen and scrollback, wrapped lines joined.
    pub fn session_read(&self, name: &str, lines: usize) -> Result<String> {
        let (a, _) = self.current(name)?;
        let raw = self.session_read_raw(name, Some(lines))?;
        // A suggested prompt is drawn dim in an empty input box; as plain text it would read as
        // the person's words, so it is labelled.
        let text = crate::composing::label_suggestion(self.live_harness(&a), &raw);
        // Harness UIs pad the screen with empty rows; they carry nothing.
        let trimmed: Vec<_> = text
            .iter()
            .filter(|l| !l.trim().is_empty())
            .map(String::as_str)
            .collect();
        Ok(trimmed[trimmed.len().saturating_sub(lines)..].join("\n"))
    }
    pub(crate) fn check_session_creation(&self, argv: &[String]) -> Result<()> {
        ensure!(
            self.allow_shell_creation || !harness(argv).is_empty(),
            "shell input refused (requires --allow-shell): this starts a shell"
        );
        Ok(())
    }
    /// Register (project by name, default the cwd's folder name), opt in to terminal input
    /// and start. Names are unique across the whole state: they are msg addresses.
    /// With `worktree` (branch, base) the session runs in a new git worktree of the cwd's repo
    /// (project default: the repo's folder name); `model` sets an OpenCode session's model.
    /// `packet` (optional task, documents) and `memory` words form one ready-session first prompt.
    #[allow(clippy::too_many_arguments)]
    pub fn session_add(
        &self,
        name: &str,
        cwd: &Path,
        project: Option<&str>,
        argv: Vec<String>,
        conversation: Option<&str>,
        worktree: Option<(&str, Option<&str>)>,
        model: Option<&str>,
        packet: Option<(Option<&Path>, &[PathBuf])>,
        memory: Option<&str>,
    ) -> Result<Value> {
        crate::action::Actor::from_env(self).require_session(self)?;
        self.check_session_creation(&argv)?;
        // Moving a session from another tool: start it already resuming its conversation.
        if let Some(c) = conversation {
            ensure!(
                !harness(&argv).is_empty(),
                "--conversation needs a claude, codex or opencode command"
            );
            ensure!(conversation_id(c), "invalid conversation ID");
        }
        let cwd = fs::canonicalize(cwd).context("cwd")?;
        effective_cwd(&argv, &cwd.to_string_lossy())?;
        check_codex_resume(&argv, conversation, &cwd.to_string_lossy())?;
        // Claude resumes only what it has a transcript for (where this computer has its store).
        if let Some(c) = conversation
            && worktree.is_none()
            && harness(&argv) == "claude"
            && let Some(dir) = claude_transcripts(&argv, &cwd.to_string_lossy())?
        {
            ensure!(
                dir.join(format!("{c}.jsonl")).is_file(),
                "conversation_unknown: claude has no transcript for {c} in {}; start without --conversation, or give the ID of one of the files there",
                dir.display()
            );
        }
        // Without --project: the caller's project, else the one this folder belongs to.
        let chosen = match project {
            Some(_) => None,
            None => project_for(&self.registry()?, &cwd),
        };
        let mut packet = packet
            .map(|(task, read)| {
                ensure!(
                    task.is_some() || memory.is_some(),
                    "--task or --memory is required with --read"
                );
                StartPacket::resolve_optional(&cwd, task, read)
            })
            .transpose()?;
        if memory.is_some() && packet.is_none() {
            packet = Some(StartPacket::resolve_optional(&cwd, None, &[])?);
        }
        ensure!(
            !self.registry()?.agents.iter().any(|a| a.name == name),
            "conflict: a session named {name} already exists"
        );
        // Refused before registering, so a refused add leaves no stopped profile behind.
        self.prepare_server()?;
        let argv = match model {
            Some(m) => crate::worktree::with_model(argv, m)?,
            None => argv,
        };
        crate::validate_name(name)?;
        crate::validate_argv(&argv)?;
        let selected_memory = memory
            .map(|words| {
                let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
                let config = crate::app::keys::config_path()
                    .and_then(|p| fs::read_to_string(p).ok())
                    .unwrap_or_default();
                let root = project
                    .and_then(|n| {
                        self.registry()
                            .ok()?
                            .projects
                            .into_iter()
                            .find(|p| p.name == n)
                    })
                    .or_else(|| chosen.clone())
                    .map(|p| PathBuf::from(p.root))
                    .unwrap_or_else(|| crate::worktree::project_root(&cwd));
                crate::memory_packet::Selection::select(&config, &home, words, &root)
            })
            .transpose()?;
        // Last check-and-create step: everything that can refuse runs before it.
        let (cwd, wt) = match worktree {
            Some((branch, base)) => {
                let (path, w) = crate::worktree::create(&cwd, name, branch, base)?;
                (path, Some(w))
            }
            None => (cwd, None),
        };
        let folder = wt.as_ref().map_or(cwd.as_path(), |w| Path::new(&w.repo));
        let pname = match (project, &chosen) {
            (Some(p), _) => p.to_string(),
            (None, Some(p)) => p.name.clone(),
            // A new folder: a project of that name (a person starting work somewhere new).
            (None, None) => folder
                .file_name()
                .and_then(|n| n.to_str())
                .context("cwd has no folder name; pass --project")?
                .to_string(),
        };
        let existing = chosen.or_else(|| {
            self.registry()
                .ok()?
                .projects
                .into_iter()
                .find(|p| p.name == pname)
        });
        let pid = match existing {
            Some(p) => p.id,
            None => {
                // The project is the repository, not the folder or worktree its first session sat in.
                let root = crate::worktree::project_root(&cwd);
                self.register_project(&pname, &root)?.id
            }
        };
        let a = self.register_agent_with(&pid, name, &cwd, argv, "generic", true)?;
        // The session that started this one may close it even from another project.
        let starter = std::env::var("PCTL_AGENT_ID")
            .ok()
            .filter(|c| !c.is_empty());
        if conversation.is_some() || wt.is_some() || starter.is_some() || packet.is_some() {
            let _lock = self.lock()?;
            let mut r = self.registry()?;
            let root = r
                .projects
                .iter()
                .find(|p| p.id == a.project_id)
                .map(|p| p.root.clone());
            if let Some(x) = r.agents.iter_mut().find(|x| x.id == a.id) {
                ensure!(
                    x.name == name,
                    "session changed while preparing start packet"
                );
                if let Some(selection) = &selected_memory {
                    let packet = packet.as_mut().context("missing memory start packet")?;
                    if let Some(path) = selection.write(&self.state, name)? {
                        packet.read.insert(0, path);
                    }
                    packet.memory_note = selection.note.clone();
                }
                x.set_conversation(conversation.map(str::to_string));
                x.worktree = wt;
                x.started_by = starter;
                if let Some(p) = packet.as_mut()
                    && let Some(root) = &root
                    && !read_only(&a.argv)
                {
                    p.notes = Some(crate::notes::file(Path::new(root)).display().to_string());
                }
                x.task = packet.as_ref().and_then(|p| p.task.clone());
                x.read = packet.as_ref().map(|p| p.read.clone()).unwrap_or_default();
            }
            self.save(&r)?;
        }
        self.configure_input(&a.id, "terminal-line")?;
        let run = self.start(&a.id)?;
        let defer_name = packet.is_some()
            && match harness(&a.argv) {
                "codex" => true,
                "claude" => a.argv.iter().any(|arg| arg == "--"),
                _ => false,
            };
        let mut v = self.settled_session_naming(name, &run, defer_name)?;
        self.first_start_update(name, &mut v);
        // Sent here only, once: start, restart and restore never send it.
        if let Some(p) = packet {
            if let Some(note) = &p.memory_note {
                v["memory_note"] = json!(note);
            }
            let sent = self.prompt_checked(name, None, &p.prompt(), true, defer_name || harness(&a.argv) == "claude", true, conversation.is_some() && matches!(harness(&a.argv), "claude" | "codex"), None).with_context(|| {
                format!("start_packet: {name} started but its first prompt was not sent; send it with pctl session prompt")
            })?;
            v["first_prompt"] = sent;
        }
        if defer_name {
            // The first packet owns the composer before its idle-only native rename.
            v["harness_name"] = if v["first_prompt"]["result"].as_str().is_some_and(|result| {
                result.starts_with("delivered") || result.starts_with("queued")
            }) {
                self.name_harness(name, true, true)
            } else {
                json!({"result":"deferred", "reason":"first task was not delivered or queued"})
            };
        }
        Ok(v)
    }
    /// Restart in the same conversation. Refuses a session that is mid-turn unless forced.
    /// Start a stopped registration in its saved conversation (after `agent edit`, a terminate,
    /// or a skipped restore). Refused while it has a run, and when the conversation is unknown
    /// unless `new`.
    pub fn session_start(&self, name: &str, new: bool) -> Result<Value> {
        self.session_start_seen(name, new, &Seen::default())
    }
    /// The session and run a rule saw are checked first, before anything is dropped, ended or
    /// started (`check_seen`); the launch is then by the agent id that was checked, never the name.
    pub(crate) fn session_start_seen(&self, name: &str, new: bool, seen: &Seen) -> Result<Value> {
        let a = self.by_name(&self.registry()?, name)?.clone();
        self.start_agent(&a, new, seen)
    }
    /// The start proper, of one registration: every later step uses its id, never the name again.
    fn start_agent(&self, a: &Agent, new: bool, seen: &Seen) -> Result<Value> {
        let name = a.name.as_str();
        self.check_session_creation(&a.argv)?;
        self.check_seen(a, seen)?;
        self.drop_lost_run(a, seen)?;
        let r = self.registry()?;
        ensure!(
            !r.runs.iter().any(|x| x.agent_id == a.id),
            "has_run: {name} already has a run; use restart"
        );
        let adopted = self.fresh_or_known(a, new)?;
        let run = self.start(&a.id)?;
        let mut v = self.settled_session(name, &run)?;
        self.first_start_update(name, &mut v);
        Ok(with_adopted(v, adopted))
    }
    pub fn session_restart(&self, name: &str, force: bool, new: bool) -> Result<Value> {
        self.session_restart_seen(name, force, new, &Seen::default())
    }
    /// A session and run seen by a rule are checked before anything else, the recovery of a lost
    /// run included (`check_seen`).
    pub(crate) fn session_restart_seen(
        &self,
        name: &str,
        force: bool,
        new: bool,
        seen: &Seen,
    ) -> Result<Value> {
        let a = self.by_name(&self.registry()?, name)?.clone();
        // A restart starts the session's program again: a shell needs the shell rule.
        self.check_session_creation(&a.argv)?;
        self.check_seen(&a, seen)?;
        let v = self.session_get(name)?;
        // What was read is the session and run that were checked, or it is refused.
        same_session_run(&v, &a, seen)?;
        let s = v["status"].as_str().unwrap_or("");
        ensure!(
            s != "blocked",
            "blocked: {name} is waiting for a human decision; not restarting it"
        );
        ensure!(
            force || !matches!(s, "working" | "starting"),
            "busy: {name} is {s}; wait or pass --force"
        );
        // A lost session (its pane is gone) has no process to restart: it starts again instead.
        if s == "lost" && self.drop_lost_run(&a, seen)? {
            return self.start_agent(&a, new, seen);
        }
        // The run restarted is the one seen (the one read now when nothing was seen), by this
        // registration's id; `restart` refuses another under its lock.
        let run_id = match seen.run.as_deref().filter(|_| seen.agent.is_some()) {
            Some(run) => run.to_string(),
            None => self
                .registry()?
                .runs
                .iter()
                .find(|x| x.agent_id == a.id)
                .map(|x| x.id.clone())
                .with_context(|| format!("stopped: {name} has no run"))?,
        };
        // Before `fresh_or_known` (which with --new forgets the conversation): a run that is not
        // the one to restart refuses here, with nothing changed.
        ensure!(
            self.registry()?
                .runs
                .iter()
                .any(|x| x.agent_id == a.id && x.id == run_id),
            "stale_run: expected-run does not match current run"
        );
        if new {
            // The saved conversation goes only after the guard of the run, under one lock.
            check_codex_resume(&a.argv, None, &a.cwd)?;
            let run = self.restart_fresh(&a.id, &run_id, force)?;
            return self.settled_session(name, &run);
        }
        let adopted = self.fresh_or_known(&a, false)?;
        let run = self.restart(&a.id, &run_id, force)?;
        self.settled_session(name, &run)
            .map(|v| with_adopted(v, adopted))
    }
    /// The registration and run a rule was decided on must be the ones there now: the name may have
    /// been given to another session, and a run may have replaced the one seen (a run that has
    /// since ended is fine, the later steps refuse a run that exists).
    fn check_seen(&self, a: &Agent, seen: &Seen) -> Result<()> {
        ensure!(
            seen.agent.as_deref().is_none_or(|id| id == a.id),
            "changed: {} is not the session you asked about; ask again",
            a.name
        );
        let r = self.registry()?;
        ensure!(
            run_matches(seen, r.runs.iter().find(|x| x.agent_id == a.id)),
            "stale_run: expected-run does not match current run"
        );
        Ok(())
    }
    fn settled_session(&self, name: &str, run: &Run) -> Result<Value> {
        self.settled_session_naming(name, run, false)
    }
    fn settled_session_naming(&self, name: &str, run: &Run, defer_name: bool) -> Result<Value> {
        std::thread::sleep(Duration::from_millis(500));
        let r = self.registry()?;
        let pane = self.guard(&r, &run.agent_id, &run.id, false)?;
        if pane.dead {
            let lines = self.session_read(name, 12)?;
            bail!(
                "start_failed: {name} exited during startup (exit status {}); last screen lines:\n{lines}",
                pane.exit
            );
        }
        let mut view = self.session_get(name)?;
        if !defer_name {
            view["harness_name"] = self.name_harness(name, true, false);
        }
        Ok(view)
    }
    /// Refuse an accidental fresh conversation (conversation_unknown); `new` asks for one
    /// explicitly and forgets the old ID so Claude gets a new fixed session ID.
    ///
    /// A saved conversation that belongs to another harness is dropped (the profile moved on)
    /// and refused. Claude's own store is checked when this computer has one: a saved ID Claude
    /// has no transcript for is adopted only when the last run wrote exactly one transcript in
    /// the folder and no other session owns it; else it is refused naming the candidates.
    /// Returns the adopted ID.
    fn fresh_or_known(&self, a: &Agent, new: bool) -> Result<Option<String>> {
        effective_cwd(&a.argv, &a.cwd)?;
        if new {
            check_codex_resume(&a.argv, None, &a.cwd)?;
            let _lock = self.lock()?;
            let mut r = self.registry()?;
            let current = r
                .agents
                .iter()
                .find(|x| x.id == a.id)
                .context("session missing")?;
            check_expected(self, &r, current)?;
            ensure!(
                !r.runs.iter().any(|run| run.agent_id == a.id),
                "has_run: session started while preparing a new conversation"
            );
            if let Some(x) = r.agents.iter_mut().find(|x| x.id == a.id) {
                x.set_conversation(None);
            }
            self.save(&r)?;
            lifecycle_expected(self, &r, &a.id)?;
            return Ok(None);
        }
        if let Some(other) = a.conversation_foreign() {
            let _lock = self.lock()?;
            let mut r = self.registry()?;
            if let Some(x) = r.agents.iter_mut().find(|x| x.id == a.id) {
                x.set_conversation(None);
            }
            self.save(&r)?;
            bail!(
                "conversation_unknown: {}'s saved conversation belongs to {other}, not {}; it was dropped. Pass --new for a fresh conversation, or bring a real one with session add --conversation",
                a.name,
                harness(&a.argv)
            );
        }
        ensure!(
            !conversation_unknown(a),
            "conversation_unknown: {} has no known conversation ID; pass --new to start a fresh conversation",
            a.name
        );
        check_codex_resume(&a.argv, a.conversation.as_deref(), &a.cwd)?;
        check_kimi_resume(a)?;
        self.claude_conversation_known(a)
    }
    /// Claude resumes only a conversation it has a transcript for. Where this computer has Claude's
    /// store and none matches the saved ID, adopt the one transcript the last run wrote, or refuse.
    fn claude_conversation_known(&self, a: &Agent) -> Result<Option<String>> {
        let picks = harness_args(&a.argv)
            .iter()
            .any(|x| ["-r", "--resume", "-c", "--continue", "--session-id"].contains(&x.as_str()));
        let (Some(id), "claude", false) = (&a.conversation, harness(&a.argv), picks) else {
            return Ok(None);
        };
        let Some(dir) = claude_transcripts(&a.argv, &a.cwd)? else {
            return Ok(None);
        };
        if dir.join(format!("{id}.jsonl")).is_file() {
            return Ok(None);
        }
        ensure!(
            !is_agent_on(&a.argv),
            "conversation_unknown: launcher has no transcript for {id} in {}; no other conversation was adopted",
            dir.display()
        );
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        let window = r
            .runs
            .iter()
            .find(|x| x.agent_id == a.id)
            .map(|x| (x.started_at, now()))
            .or_else(|| a.last_run());
        let written = claude_written(&dir);
        let owned = |t: &str| {
            r.agents
                .iter()
                .any(|x| x.id != a.id && x.conversation.as_deref() == Some(t))
        };
        let by_last_run: Vec<_> = window
            .map(|(from, to)| {
                written
                    .iter()
                    .filter(|(_, at)| *at >= from && *at <= to + 2)
                    .collect()
            })
            .unwrap_or_default();
        if let [(found, _)] = by_last_run[..]
            && !owned(found)
        {
            let found = found.clone();
            if let Some(x) = r.agents.iter_mut().find(|x| x.id == a.id) {
                x.set_conversation(Some(found.clone()));
            }
            self.save(&r)?;
            return Ok(Some(found));
        }
        let candidates: Vec<String> = written
            .iter()
            .take(5)
            .map(|(t, at)| {
                let owner = r
                    .agents
                    .iter()
                    .find(|x| x.conversation.as_deref() == Some(t))
                    .map_or(String::new(), |x| format!(", owned by {}", x.name));
                format!("{t} ({}s ago{owner})", now().saturating_sub(*at))
            })
            .collect();
        bail!(
            "conversation_unknown: {} has saved conversation {id}, which claude has no transcript for in {}; newest there: {}. To take one: pctl session remove {} and pctl session add --name {} --cwd {} --conversation <id> -- <argv>; or pass --new for a fresh conversation",
            a.name,
            dir.display(),
            if candidates.is_empty() {
                "none".to_string()
            } else {
                candidates.join("; ")
            },
            a.name,
            a.name,
            a.cwd
        )
    }
    /// Start again, in the same conversation, every profile whose run was lost with its pane
    /// (reboot, killed server). Live and exited runs are left alone. Non-interactive: the login
    /// carrier calls it from a pane allowed to start the server, which it also does.
    /// The session's run when its pane is gone from this server (proven as `session_restore` proves
    /// it) and its program has ended, dropped so the session can start again in its conversation.
    /// Whether one was dropped.
    pub(crate) fn drop_lost_run(&self, a: &Agent, seen: &Seen) -> Result<bool> {
        let _op = self.op_lock(&a.id)?;
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        let current = r
            .agents
            .iter()
            .find(|agent| agent.id == a.id)
            .context("session missing")?;
        check_expected(self, &r, current)?;
        let Some(run) = r.runs.iter().find(|x| x.agent_id == a.id).cloned() else {
            return Ok(false);
        };
        // Under the lock: the run dropped is the one seen.
        ensure!(
            run_matches(seen, Some(&run)),
            "stale_run: expected-run does not match current run"
        );
        let panes = match self.server() {
            Err(_) => {
                vec![]
            }
            Ok(m) if m.is_empty() || m == r.server_instance => self.panes()?,
            Ok(_) => bail!("server identity changed; restore refused"),
        };
        if panes.iter().any(|p| p.pane == run.pane && p.run == run.id) {
            return Ok(false);
        }
        // Its pane is gone; its program must be too, or a second one would share the conversation.
        ensure!(
            crate::process_ended(&run)?,
            "old_process_survived: {}'s program still runs without its pane; no new run created",
            a.name
        );
        r.runs.retain(|x| x.id != run.id);
        self.save(&r)?;
        self.audit(
            "restore",
            &a.name,
            &format!("cleared lost run {} at {}", run.id, now()),
        )?;
        lifecycle_expected(self, &r, &a.id)?;
        Ok(true)
    }
    pub fn session_restore(&self, new: bool) -> Result<Value> {
        self.prepare_server()?;
        let first = self.read_lost()?;
        self.restore_lost(new, first.lost)
    }
    /// The runs whose pane is gone from this server, read under the registry lock. A program that
    /// outlived its pane keeps its run, recorded the whole time (the session stays lost): a start
    /// beside it would put a second program on its conversation.
    fn read_lost(&self) -> Result<LostReading> {
        let _lock = self.lock()?;
        let r = self.registry()?;
        let server = self.server().ok();
        let panes = match &server {
            None => {
                // Checked before touching the registry, so a refused restore loses nothing.
                vec![]
            }
            Some(m) if m.is_empty() || *m == r.server_instance => self.panes()?,
            Some(_) => bail!("server identity changed; restore refused"),
        };
        let alive = |x: &Run| panes.iter().any(|p| p.pane == x.pane && p.run == x.id);
        let survived: Vec<Run> = r
            .runs
            .iter()
            .filter(|x| !alive(x) && !crate::process_ended(x).unwrap_or(false))
            .cloned()
            .collect();
        let names: HashMap<String, String> = r
            .agents
            .iter()
            .map(|a| (a.id.clone(), a.name.clone()))
            .collect();
        let name = |x: &Run| names.get(&x.agent_id).cloned().unwrap_or("?".into());
        // A new server needs a registry with no runs, which a survivor's run must stay in.
        ensure!(
            server.is_some() || survived.is_empty(),
            "old_process_survived: {} still run without the server; end them, then restore",
            survived.iter().map(name).collect::<Vec<_>>().join(", ")
        );
        let lost = r
            .runs
            .iter()
            .filter(|x| !alive(x) && !survived.iter().any(|k| k.id == x.id))
            .cloned()
            .collect();
        Ok(LostReading {
            server,
            lost,
            survived,
            names,
            runs: r.runs.clone(),
        })
    }
    /// Restore the lost runs `candidates` (read before). Each session is handled in place, holding
    /// its operation lock from the second reading to its last write: a run is never taken out of the
    /// registry to be put back later, only a run that is still the same lost run is acted on, and a
    /// session another action is working on is left exactly as it was. Only a restore without a
    /// server has to set runs aside (`restore_bootstrap`).
    pub(crate) fn restore_lost(&self, new: bool, candidates: Vec<Run>) -> Result<Value> {
        let mut out = vec![];
        let mut held = vec![];
        let mut held_agents = std::collections::HashSet::new();
        let mut mine = vec![];
        let name_of = |id: &str| {
            self.registry()
                .ok()
                .and_then(|r| r.agents.iter().find(|a| a.id == id).map(|a| a.name.clone()))
                .unwrap_or("?".into())
        };
        for run in candidates {
            match self.op_try(&run.agent_id) {
                Ok(guard) => {
                    held.push(guard);
                    held_agents.insert(run.agent_id.clone());
                    mine.push(run);
                }
                Err(e) => out.push(
                    json!({"name": name_of(&run.agent_id), "agent_id": run.agent_id,
                    "run_id": null, "error": format!("{e:#}; left as it was")}),
                ),
            }
        }
        // The reading that counts is the one taken with the guards held.
        let current = self.read_lost()?;
        for x in &current.survived {
            let name = current
                .names
                .get(&x.agent_id)
                .cloned()
                .unwrap_or("?".into());
            out.push(json!({"name": name, "agent_id": x.agent_id, "run_id": null,
                "error": format!("old_process_survived: {name}'s program still runs without its pane; no new run created")}));
        }
        let mut same = vec![];
        for run in mine {
            if current.lost.iter().any(|l| l.id == run.id) {
                same.push(run);
            } else {
                out.push(json!({"name": name_of(&run.agent_id), "agent_id": run.agent_id,
                    "run_id": null, "error": "changed: this session changed while it was being restored; left as it is"}));
            }
        }
        // Without a server, a recorded run of a session this restore does not hold cannot be set
        // aside to bring one up, and cannot be hidden: that is known before anything is changed,
        // a saved conversation included.
        if current.server.is_none()
            && !same.is_empty()
            && current
                .runs
                .iter()
                .any(|x| !held_agents.contains(&x.agent_id))
        {
            for run in &same {
                out.push(json!({"name": name_of(&run.agent_id), "agent_id": run.agent_id, "run_id": null,
                    "error": "busy: a session with a recorded run is in use by another action; the server cannot be started without hiding it; nothing changed"}));
            }
            drop(held);
            return Ok(json!({"restored": out}));
        }
        // Which can start: the conversation is checked first, with nothing removed. A session whose
        // conversation is unknown keeps its lost run, so a later `restore --new` (a human's choice)
        // still finds it.
        let mut starts = vec![];
        for run in same {
            let a = self
                .registry()?
                .agents
                .iter()
                .find(|a| a.id == run.agent_id)
                .context("agent not found")?
                .clone();
            // Every check first, every mutation after: a fresh conversation (`--new`) is only
            // checked here (the saved one is forgotten once the start is certain, below).
            let checked = if new {
                check_codex_resume(&a.argv, None, &a.cwd)
            } else {
                self.fresh_or_known(&a, false).map(drop)
            };
            match checked {
                Ok(()) => starts.push((a, run)),
                Err(e) => out.push(json!({"name": a.name, "agent_id": a.id,
                    "run_id": null, "error": format!("{e:#}")})),
            }
        }
        #[cfg(test)]
        BEFORE_BOOTSTRAP.with_borrow(|hook| {
            if let Some(hook) = hook {
                hook(self)
            }
        });
        let mut done = std::collections::HashSet::new();
        if current.server.is_none() && !starts.is_empty() {
            self.restore_bootstrap(&starts, &held_agents, new, &mut out, &mut done)?;
        }
        for (a, run) in starts {
            if done.contains(&a.id) {
                continue;
            }
            let seen = Seen {
                agent: Some(a.id.clone()),
                run: Some(run.id.clone()),
            };
            let result = self
                .drop_lost_run(&a, &seen)
                .and_then(|dropped| {
                    ensure!(
                        dropped,
                        "alive again: {}'s pane is back; left as it is",
                        a.name
                    );
                    self.audit(
                        "restore",
                        &a.name,
                        &format!("cleared lost run {} at {}", run.id, now()),
                    )
                })
                .and_then(|()| {
                    if new {
                        self.forget_conversation(&a.id)
                    } else {
                        Ok(())
                    }
                })
                .and_then(|()| self.start(&a.id))
                .and_then(|run| self.settled_session(&a.name, &run).map(|_| run.id));
            out.push(json!({"name": a.name, "agent_id": a.id,
                "run_id": result.as_ref().ok(), "error": result.as_ref().err().map(|e| format!("{e:#}"))}));
        }
        drop(held);
        Ok(json!({"restored": out}))
    }
    /// Forget a session's saved conversation (`restore --new`), once its start is certain.
    fn forget_conversation(&self, agent: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        if let Some(x) = r.agents.iter_mut().find(|x| x.id == agent) {
            x.set_conversation(None);
        }
        self.save(&r)
    }
    /// A server is brought up by the first session that starts, and a new server needs a registry
    /// with no runs. In one registry lock section, with the operation locks of the sessions
    /// concerned held by the caller, the runs are set aside and the first session that starts brings
    /// the server up; every run that has not been replaced goes back, and a session that failed is
    /// reported once and left alone. If a recorded run belongs to a session the caller does not
    /// hold, nothing is set aside: those records are not hidden, and nothing changes.
    fn restore_bootstrap(
        &self,
        starts: &[(Agent, Run)],
        held: &std::collections::HashSet<String>,
        new: bool,
        out: &mut Vec<Value>,
        done: &mut std::collections::HashSet<String>,
    ) -> Result<()> {
        let mut launched = None;
        {
            let _lock = self.lock()?;
            let mut r = self.registry()?;
            // The decision is the one taken under this lock, not the one of the readings before.
            if self.server().is_ok() {
                return Ok(());
            }
            let busy: Vec<String> = r
                .runs
                .iter()
                .filter(|x| !held.contains(&x.agent_id))
                .map(|x| x.agent_id.clone())
                .collect();
            if !busy.is_empty() {
                for (a, _) in starts {
                    out.push(json!({"name": a.name, "agent_id": a.id, "run_id": null,
                        "error": "busy: a session with a recorded run is in use by another action; the server cannot be started without hiding it; nothing changed"}));
                    done.insert(a.id.clone());
                }
                return Ok(());
            }
            let mut tried = vec![];
            for (a, run) in starts {
                if !r.runs.iter().any(|x| x.id == run.id) {
                    out.push(json!({"name": a.name, "agent_id": a.id, "run_id": null,
                        "error": "changed: this session changed while it was being restored; left as it is"}));
                    done.insert(a.id.clone());
                    continue;
                }
                tried.push((a, run));
            }
            let parked = std::mem::take(&mut r.runs);
            for (a, _) in &tried {
                // The preconditions above hold: only now is the saved conversation forgotten.
                if new && let Some(x) = r.agents.iter_mut().find(|x| x.id == a.id) {
                    x.set_conversation(None);
                }
                match self.start_locked(&_lock, &mut r, &a.id, None) {
                    Ok(run) => {
                        launched = Some(((*a).clone(), run));
                        break;
                    }
                    Err(e) if e.downcast_ref::<crate::AdmissionChanged>().is_some() => {
                        return Err(e);
                    }
                    Err(e) => {
                        out.push(json!({"name": a.name, "agent_id": a.id,
                            "run_id": null, "error": format!("{e:#}")}));
                        done.insert(a.id.clone());
                    }
                }
            }
            let kept: Vec<Run> = parked
                .into_iter()
                .filter(|p| !r.runs.iter().any(|x| x.agent_id == p.agent_id))
                .filter(|p| !launched.as_ref().is_some_and(|(a, _)| a.id == p.agent_id))
                .collect();
            r.runs.extend(kept);
            self.save(&r)?;
        }
        if let Some((a, run)) = launched {
            let result = self.settled_session(&a.name, &run).map(|_| run.id.clone());
            out.push(json!({"name": a.name, "agent_id": a.id,
                "run_id": result.as_ref().ok(), "error": result.as_ref().err().map(|e| format!("{e:#}"))}));
            done.insert(a.id.clone());
        }
        Ok(())
    }
    /// SessionStart hook (Claude Code and Codex): record the harness's session ID for the
    /// caller's current run. Outside PCTL, or for a stale run, it does nothing and succeeds.
    pub fn session_hook(&self, input: &str) -> Result<Value> {
        crate::action::Actor::from_env(self).require_session(self)?;
        let (Ok(agent), Ok(run)) = (std::env::var("PCTL_AGENT_ID"), std::env::var("PCTL_RUN_ID"))
        else {
            return Ok(json!({"recorded": false, "reason": "not inside a PCTL session"}));
        };
        let v: Value = serde_json::from_str(input).context("hook input is not JSON")?;
        let id = v["session_id"].as_str().filter(|s| conversation_id(s));
        let Some(id) = id else {
            return Ok(json!({"recorded": false, "reason": "no session_id"}));
        };
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        if !r.runs.iter().any(|x| x.agent_id == agent && x.id == run) {
            return Ok(json!({"recorded": false, "reason": "stale run"}));
        }
        let a = r
            .agents
            .iter()
            .find(|a| a.id == agent)
            .context("unknown agent")?;
        if harness(&a.argv) == "codex" {
            let rollout = require_profile_rollout(&a.argv, id)?;
            ensure!(
                rollout.cwd == effective_cwd(&a.argv, &a.cwd)?,
                "conversation_unknown: hook rollout cwd does not match session cwd"
            );
            self.audit("codex_conversation", &run, &json!({
                "source": "session hook", "conversation": id, "path": rollout.path, "cwd": rollout.cwd,
            }).to_string())?;
        }
        let a = r
            .agents
            .iter_mut()
            .find(|a| a.id == agent)
            .context("unknown agent")?;
        if a.conversation.as_deref() != Some(id) {
            a.set_conversation(Some(id.to_string()));
            self.save(&r)?;
        }
        Ok(json!({"recorded": true, "conversation": id}))
    }
    /// Unregister a session that has no run (test names, retired workers), so it stops being
    /// a msg address. A session with a run, even an exited or lost one, is refused.
    pub fn session_remove(&self, name: &str) -> Result<Value> {
        self.session_remove_seen(name, None)
    }
    /// `session_remove` of the session a rule saw (`agent`): the name must still be that
    /// registration, or it refuses.
    pub(crate) fn session_remove_seen(&self, name: &str, agent: Option<&str>) -> Result<Value> {
        let _op = self.op_lock(&self.by_name(&self.registry()?, name)?.id.clone())?;
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        if let Some(agent) = agent {
            ensure!(
                self.by_name(&r, name)?.id == agent,
                "changed: {name} is not the session you asked about; ask again"
            );
        }
        self.unregister_locked(&mut r, name)
    }
    fn unregister_locked(&self, r: &mut Registry, name: &str) -> Result<Value> {
        let id = self.by_name(r, name)?.id.clone();
        ensure!(
            !r.runs.iter().any(|x| x.agent_id == id),
            "has_run: {name} still has a run; terminate it first"
        );
        r.agents.retain(|a| a.id != id);
        self.save(r)?;
        self.audit("remove", "-", &format!("unregistered {name}"))?;
        Ok(json!({"removed": name, "agent_id": id}))
    }
    /// Close a settled session in one step: stop it if it has a run, then unregister it, moving a
    /// worktree session's folder to ~/.Trash first when it can be checked (else it is left; with
    /// `keep_worktree` it is never moved). Refused while it is working or blocked, so an
    /// unfinished hand-over is never lost; there is no `--force`. The record already holding
    /// everything `session add --conversation` needs to bring it back goes to the caller and to
    /// `<state>/closed.jsonl`. `closer` is checked against the registry under its lock before
    /// anything is touched (see `close_caller`). Reached only through `action::do_action`, which
    /// decides `keep_worktree` and `closer` from the table.
    pub(crate) fn session_close_with(
        &self,
        name: &str,
        note: Option<&str>,
        outcome: Option<&str>,
        keep_worktree: bool,
        closer: Closer,
    ) -> Result<Value> {
        ensure!(
            note.is_none_or(|n| n.len() <= 500),
            "note must be at most 500 bytes"
        );
        ensure!(
            outcome.is_none_or(|o| ["accepted", "reworked", "escalated", "abandoned"].contains(&o)),
            "outcome must be one of accepted, reworked, escalated, abandoned"
        );
        // Held from the reading of the status to the last step: nothing replaces the run between.
        let _op = self.op_lock(&self.by_name(&self.registry()?, name)?.id.clone())?;
        let before = self.session_get(name)?;
        close_ready(name, before["status"].as_str().unwrap_or("unknown"))?;
        let _lock = self.lock()?;
        let mut r = self.registry()?;
        let a = self.by_name(&r, name)?.clone();
        close_caller(&r, &a, closer)?;
        let current = r.runs.iter().find(|x| x.agent_id == a.id);
        // The current run's start, else its registration: how long the session lasted.
        let started_at = current.map(|x| x.started_at).or(a.registered_at);
        let run = current.map(|x| x.id.clone());
        let mut done = vec![];
        if let Some(run) = &run {
            self.terminate_locked(&mut r, &a.id, run)?;
            done.push("stopped");
        }
        let mut worktree = Value::Null;
        let mut reason = None;
        if a.worktree.is_some() && keep_worktree {
            done.push("kept_worktree");
            self.unregister_locked(&mut r, name)?;
            done.push("unregistered");
        } else if a.worktree.is_some() {
            match self.worktree_remove_locked(&mut r, name, false) {
                Ok(v) => {
                    done.push("worktree_trashed");
                    worktree = v;
                }
                Err(e) => {
                    // The folder is left as it is (dirty, gone, moved to another branch); the
                    // session leaves anyway, or closed workers pile up as stopped rows. The record
                    // below keeps its folder and branch.
                    done.push("kept_worktree");
                    reason = Some(format!("{e:#}"));
                    self.unregister_locked(&mut r, name)?;
                    done.push("unregistered");
                }
            }
        } else {
            self.unregister_locked(&mut r, name)?;
            done.push("removed");
        }
        if self.docs_retire_by_locked(name)? > 0 {
            done.push("documents_retired");
        }
        let kept = worktree["branch_deleted"].as_bool() == Some(false);
        let branch_kept = a
            .worktree
            .as_ref()
            .filter(|_| kept)
            .map(|w| w.branch.clone());
        let project = r
            .projects
            .iter()
            .find(|p| p.id == a.project_id)
            .map_or_else(|| a.project_id.clone(), |p| p.name.clone());
        let record = json!({
            "name": a.name, "project": project, "project_id": a.project_id,
            "cwd": a.cwd, "argv": a.argv, "harness": harness(&a.argv), "conversation": a.conversation,
            "branch": a.worktree.as_ref().map(|w| w.branch.clone()),
            "repo": a.worktree.as_ref().map(|w| w.repo.clone()),
            "done": done, "branch_kept": branch_kept, "reason": reason,
            "trashed": worktree["trashed"].clone(), "note": note, "outcome": outcome,
            "started_at": started_at, "closed_at": now(),
            "task": a.task, "read": a.read, "by": crate::action::current_actor(),
        });
        // The session has left the list by now: a log that cannot be written is audited, it does
        // not fail the close.
        if let Err(e) = append_closed(
            &self.state,
            &serde_json::to_string(&record)?,
            CLOSED_LOG_CAP,
        ) {
            let _ = self.audit("closed_log_failed", "-", &format!("{name}: {e:#}"));
        }
        self.audit(
            "close",
            run.as_deref().unwrap_or("-"),
            &format!("{name}: {}", done.join("+")),
        )?;
        // The size line is for the caller only; the log keeps the record.
        let mut answer = record;
        if let Some(root) = r.projects.iter().find(|p| p.id == a.project_id) {
            let budget = crate::app::keys::config_path()
                .and_then(|p| fs::read_to_string(p).ok())
                .and_then(|t| state_budget(&t));
            let size = progress_fields(Path::new(&root.root), budget);
            if let (Some(answer), Some(size)) = (answer.as_object_mut(), size.as_object()) {
                answer.extend(size.clone());
            }
        }
        if !r
            .agents
            .iter()
            .any(|other| other.project_id == a.project_id)
        {
            let documents_done = self
                .project_listed_documents(&project)
                .is_ok_and(|docs| docs.is_empty());
            let when = if documents_done {
                ""
            } else {
                "once its listed documents are marked done, "
            };
            answer["project_empty"] = json!(true);
            answer["project_notice"] = json!(format!(
                "Project {} is now empty; {when}remove it with: pctl project remove {}",
                crate::shell_quote(&project),
                crate::shell_quote(&project)
            ));
        }
        Ok(answer)
    }
    /// The session name and whether the resolved caller belongs to its current run.
    pub fn session_whoami(&self) -> Result<Value> {
        let actor = crate::action::Actor::from_env(self);
        actor.require_session(self)?;
        let agent = std::env::var("PCTL_AGENT_ID").context("not inside a PCTL session")?;
        let run = actor.run_id(self).unwrap_or_default();
        let r = self.registry()?;
        let a = r
            .agents
            .iter()
            .find(|a| a.id == agent)
            .context("unknown PCTL_AGENT_ID")?;
        let current = r.runs.iter().any(|x| x.agent_id == agent && x.id == run);
        Ok(json!({"name": a.name, "agent_id": a.id, "current_run": current}))
    }
}

impl Core {
    /// After a session's first start: an update menu on its screen is taken (in the background
    /// for the app and the bridge, which must not wait on it). Inline, the outcome goes in `v`.
    pub(crate) fn first_start_update(&self, name: &str, v: &mut Value) {
        if !update::MENUS.iter().any(|(h, ..)| v["harness"] == *h) || !v["conversation"].is_null() {
            return;
        }
        if update::IN_BACKGROUND.load(std::sync::atomic::Ordering::Relaxed) {
            let (core, name) = (self.clone(), name.to_string());
            std::thread::spawn(move || {
                let _ = core.take_update(&name);
            });
            return;
        }
        let taken = self.take_update(name);
        if let Ok(Some(_)) | Err(_) = &taken
            && let Ok(now) = self.session_get(name)
        {
            *v = now;
        }
        match taken {
            Ok(Some(u)) => v["update"] = u,
            Ok(None) => {}
            Err(e) => v["update"] = json!({"outcome": "failed", "error": format!("{e:#}")}),
        }
    }
    /// Wait for the session's update menu; None once its harness is ready without one.
    fn update_menu(&self, name: &str) -> Result<Option<update::Menu>> {
        let until = std::time::Instant::now() + update::MENU_WAIT;
        while std::time::Instant::now() < until {
            let screen = self.session_read(name, 40)?;
            if let Some(m) = update::menu(&screen) {
                return Ok(Some(m));
            }
            // A run that has not drawn yet is not ready.
            if screen.trim().is_empty() {
                std::thread::sleep(update::POLL);
                continue;
            }
            let s = self.session_get(name)?;
            if s["status"] == "idle"
                || matches!(s["process"].as_str(), Some("exited" | "stopped" | "lost"))
            {
                return Ok(None);
            }
            std::thread::sleep(update::POLL);
        }
        Ok(None)
    }
    /// Take the update the harness offers, start it again with the same command line, and say
    /// the versions before and after. A version that went down is put back; one that did not
    /// change has the menu skipped this time, once.
    pub fn take_update(&self, name: &str) -> Result<Option<Value>> {
        let Some(m) = self.update_menu(name)? else {
            return Ok(None);
        };
        let (a, run) = self.current(name)?;
        let program = update::program(&a.argv);
        let before = program
            .as_deref()
            .and_then(update::installed)
            .or_else(|| update::version(&m.from))
            .unwrap_or_default();
        let links = program.as_deref().map(update::links).unwrap_or_default();
        let mark = update::marker(self, &a.id);
        crate::private_dir(mark.parent().expect("updates folder"))?;
        let line = format!("{} {} → {}", m.harness, update::shown(&before), m.to);
        std::fs::write(
            &mark,
            json!({"line": line, "pid": std::process::id()}).to_string(),
        )?;
        let result = self.update_run(name, &a.id, &run.id, &links, before, &m);
        let _ = std::fs::remove_file(&mark);
        result.map(Some)
    }
    fn update_run(
        &self,
        name: &str,
        agent_id: &str,
        run_id: &str,
        links: &[(PathBuf, PathBuf)],
        before: Vec<u64>,
        m: &update::Menu,
    ) -> Result<Value> {
        self.session_keys_checked(name, &["1".into()], None, None)?;
        let until = std::time::Instant::now() + update::UPDATE_WAIT;
        while matches!(
            self.session_get(name)?["process"].as_str(),
            Some("running" | "unknown")
        ) {
            anyhow::ensure!(
                std::time::Instant::now() < until,
                "update_timeout: {} did not finish updating within {} s",
                m.harness,
                update::UPDATE_WAIT.as_secs()
            );
            std::thread::sleep(update::POLL);
        }
        let (a, _) = self.current(name)?;
        let program = update::program(&a.argv);
        let read = || {
            program
                .as_deref()
                .and_then(update::installed)
                .unwrap_or_default()
        };
        let mut after = read();
        let mut put_back = vec![];
        let outcome = if after < before {
            put_back = update::restore(links)?;
            let landed = update::shown(&after);
            after = read();
            self.audit(
                "update",
                run_id,
                &format!("downgrade to {landed} undone: {}", put_back.join(", ")),
            )?;
            "downgrade_undone"
        } else if after == before {
            "unchanged"
        } else {
            "updated"
        };
        self.restart(agent_id, run_id, false)?;
        // Gone before the new run draws: the app lists again when a screen changes.
        let _ = std::fs::remove_file(update::marker(self, agent_id));
        // Back when ready. The menu is offered again when the version did not move: skipped
        // this time, once.
        if self.update_menu(name)?.is_some() && outcome != "updated" {
            self.session_keys_checked(name, &["2".into()], None, None)?;
        }
        Ok(json!({
            "harness": m.harness, "before": update::shown(&before), "after": update::shown(&after),
            "offered": m.to, "outcome": outcome, "restored": put_back,
            "line": format!("{} {} → {}", m.harness, update::shown(&before), update::shown(&after)),
        }))
    }
}

impl Core {
    /// Serialize fresh screen evidence with native hooks; an older list snapshot cannot end a turn.
    pub(crate) fn name_turn_ready(&self, name: &str, run: &str) -> Result<bool> {
        let _lock = self.lock()?;
        let r = self.registry()?;
        let a = self.by_name(&r, name)?;
        let (raw, title, ..) = self.prompt_observation(&r, a, run)?;
        let h = self.live_harness(a);
        crate::tellq::observe_turn(
            &self.state,
            run,
            activity(h, &crate::composing::without_draft(h, &raw), &title),
        )?;
        let turn = crate::tellq::turn_state(&self.state, run)
            .context("first-turn observation unavailable")?;
        if let Some(reason) = crate::tellq::turn_terminal(&turn) {
            bail!("{reason}");
        }
        Ok(turn["delivered"] == true && turn["complete"] == true)
    }
    fn wait_name_turn_start(&self, name: &str, run: &str) -> Result<Value> {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let _ = self.name_turn_ready(name, run)?;
            let turn = crate::tellq::turn_state(&self.state, run)
                .context("first-turn observation unavailable")?;
            if turn["armed"] != true
                || turn["delivered"] != true
                || turn["seen_working"] == true
                || turn["native_started"] == true
                || turn["complete"] == true
                || Instant::now() >= deadline
            {
                return Ok(turn);
            }
            prompt_pause(100);
        }
    }
    /// Naming is best effort: a failed harness command must not undo a PCTL rename or start.
    pub(crate) fn name_harness(&self, name: &str, starting: bool, enqueue_only: bool) -> Value {
        let result = (|| -> Result<Value> {
            let r = self.registry()?;
            let a = self.by_name(&r, name)?;
            let h = harness(&a.argv);
            // Hermes's title is the key PCTL resumes its session by, so it is not renamed.
            if !matches!(h, "claude" | "codex" | "opencode") {
                return Ok(
                    json!({"result":"unsupported", "reason":"no naming adapter for this program"}),
                );
            }
            ensure!(
                name.trim() == name,
                "harness names cannot keep leading or trailing whitespace"
            );
            if h == "claude" {
                ensure!(
                    name.chars().count() <= 200,
                    "Claude names are limited to 200 characters"
                );
                if starting && !a.argv.iter().any(|arg| arg == "--") {
                    return Ok(json!({"result":"start_flag", "command":"--name"}));
                }
            }
            let Some(run) = r.runs.iter().find(|run| run.agent_id == a.id) else {
                return Ok(json!({"result":"on_start", "reason":"session is stopped"}));
            };
            if h == "opencode" {
                let id = a
                    .conversation
                    .as_deref()
                    .context("OpenCode conversation ID is unknown")?;
                // The CLI's API keeps the profile's env and server, and never sends a model prompt.
                if starting
                    && self
                        .opencode_name_api(a, "session.get", Some(id), None)
                        .is_err()
                {
                    self.opencode_name_api(
                        a,
                        "session.create",
                        None,
                        Some(json!({"id":id,"title":name})),
                    )?;
                } else {
                    self.opencode_name_api(
                        a,
                        "session.update",
                        Some(id),
                        Some(json!({"title":name})),
                    )?;
                }
                let read = self.opencode_name_api(a, "session.get", Some(id), None)?;
                ensure!(
                    read["data"]["title"] == name,
                    "OpenCode title readback differs from requested name"
                );
                return Ok(json!({"result":"set", "command":"session.update", "name":name}));
            }
            if let Some(turn) = crate::tellq::turn_state(&self.state, &run.id)
                && let Some(reason) = crate::tellq::turn_terminal(&turn)
            {
                bail!("{reason}");
            }
            let text = format!("/rename {name}");
            let sent = if enqueue_only {
                let turn = self.wait_name_turn_start(name, &run.id)?;
                crate::tellq::enqueue(self, name, &run.id, &text, "ready", true, Some("after"))?;
                let queue = crate::tellq::len(&self.state, name);
                json!({"result":"queued_idle", "queue":queue, "reason":crate::tellq::turn_reason(&turn)})
            } else {
                let view = self.session_get(name)?;
                crate::tellq::submit_idle(self, name, &text, &view)?
            };
            let mut answer =
                json!({"result":sent["result"], "command":"/rename", "queue":sent["queue"]});
            if let Some(reason) = sent.get("reason") {
                answer["reason"] = reason.clone();
            }
            Ok(answer)
        })();
        result.unwrap_or_else(|e| json!({"result":"failed", "reason":format!("{e:#}")}))
    }

    fn opencode_name_api(
        &self,
        a: &Agent,
        operation: &str,
        id: Option<&str>,
        data: Option<Value>,
    ) -> Result<Value> {
        use std::process::Stdio;
        let at = a
            .argv
            .iter()
            .position(|s| s != "env" && !env_assignment(s))
            .context("missing OpenCode program")?;
        let mut cmd = crate::child_command(&a.argv[0]);
        cmd.args(&a.argv[1..=at]).arg("api");
        let mut args = a.argv[at + 1..].iter();
        while let Some(arg) = args.next() {
            if arg == "--standalone" || arg.starts_with("--server=") {
                cmd.arg(arg);
            } else if arg == "--server" {
                cmd.arg(arg)
                    .arg(args.next().context("--server needs an address")?);
            }
        }
        cmd.arg(operation);
        if let Some(id) = id {
            cmd.args(["--param", &format!("sessionID={id}")]);
        }
        if let Some(data) = data {
            cmd.args(["--data", &data.to_string()]);
        }
        let mut child = cmd
            .current_dir(&a.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if child.try_wait()?.is_some() {
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                bail!("OpenCode naming API timed out; title not confirmed");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let out = child.wait_with_output()?;
        ensure!(
            out.status.success(),
            "OpenCode {operation} failed: {}",
            String::from_utf8_lossy(&out.stderr)
                .chars()
                .take(300)
                .collect::<String>()
        );
        if out.stdout.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&out.stdout).context("OpenCode naming API returned invalid JSON")
    }
}

#[cfg(test)]
mod tests {


    #[test]
    fn hermes_proven_composer_anchors_history_checks() {
        for history in ["API key code token", "↑/↓ Tab ←/→ Enter Esc", "*****"] {
            for screen in [
                format!("{history}\n\n❯ \n─ ready │ model │ 1s"),
                format!("{history}\n─ ready │ model │ 1s\n❯ "),
                format!("{history}\n────────────────────\n❯ \n────────────────────"),
            ] {
                assert!(!hermes_secret_prompt(&screen), "{screen}");
                assert_eq!(screen_status("hermes", &screen, ""), "idle", "{screen}");
            }
        }
    }
    #[test]
    fn hermes_unproven_frames_never_grant_input_from_words() {
        for text in [
            "opencode",
            "codex",
            "keyboard",
            "tokenizer",
            "~40 tokens",
            "decode",
        ] {
            assert!(
                hermes_secret_prompt(&format!("{text}\n↑/↓ move · Enter select")),
                "{text}"
            );
        }
    }
    #[test]
    fn hermes_unproven_credentials_match_words_with_mixed_case() {
        for label in [
            "Auth Token",
            "VAULT Code",
            "password",
            "Private Key",
            "PassPhrase Value",
            "Secret Value",
        ] {
            assert!(hermes_secret_prompt(&format!("Waiting for {label}\n> ")));
        }
    }










    #[test]
    fn damaged_answer_appearance_recovers_only_its_session_and_ends_with_the_run() {
        let temp = tempfile::tempdir().unwrap();
        let core = Core::new(temp.path().join("s"), "/does-not-exist".into()).unwrap();
        let damaged = serde_json::json!({"run_id":"damaged-run", "status":"blocked"});
        let other = serde_json::json!({"run_id":"other-run", "status":"blocked"});
        core.observe_answer(&damaged, None).unwrap();
        core.observe_answer(&other, None).unwrap();
        let other_path = core.answer_appearance_path("other-run");
        let untouched = fs::read(&other_path).unwrap();
        let path = core.answer_appearance_path("damaged-run");
        let mut previous = core.answer_appearance_revision("damaged-run").unwrap();
        for bytes in [vec![], vec![b'x'; 4097]] {
            fs::write(&path, bytes).unwrap();
            let next = core
                .observe_answer(&damaged, None)
                .expect("one damaged record cannot break list reads");
            assert_ne!(next, previous, "damage ends old presses for this session");
            assert_eq!(
                core.answer_appearance_revision("damaged-run").unwrap(),
                next
            );
            assert_eq!(core.observe_answer(&damaged, None).unwrap(), next);
            assert_eq!(fs::read(&other_path).unwrap(), untouched);
            previous = next;
        }
        core.observe_answer(
            &serde_json::json!({"run_id":"damaged-run", "status":"exited"}),
            None,
        )
        .unwrap();
        assert!(!path.exists(), "ended runs release appearance records");
        assert_eq!(fs::read(&other_path).unwrap(), untouched);
    }





    #[test]
    fn observed_answer_appearances_end_even_when_the_same_frame_returns() {
        use super::*;
        let mut appearance = AnswerAppearance::default();
        appearance.observe(true, Some(("A", 0))).unwrap();
        appearance.observe(true, Some(("A", 0))).unwrap();
        assert_eq!(appearance.revision, 0);
        appearance.observe(false, None).unwrap();
        appearance.observe(true, Some(("A", 1))).unwrap();
        assert_eq!(appearance.revision, 2);
        appearance.observe(true, Some(("B", 2))).unwrap();
        appearance.observe(true, Some(("A", 3))).unwrap();
        assert_eq!(appearance.revision, 4);
        appearance.revision = u64::MAX;
        assert!(appearance.observe(false, None).is_err());
    }

    #[test]
    fn a_capture_cannot_borrow_a_revision_from_a_later_appearance() {
        use super::*;
        let mut appearance = AnswerAppearance::default();
        appearance.observe(true, Some(("A", 0))).unwrap();
        let captured = appearance.revision;
        appearance.observe(false, None).unwrap();
        appearance.observe(true, None).unwrap();
        assert!(
            appearance
                .observe(true, Some(("A", captured)))
                .unwrap_err()
                .is::<AnswerCaptureChanged>()
        );
        assert_eq!(appearance.revision, 2);
        appearance.observe(true, Some(("A", 2))).unwrap();
    }







    #[test]
    fn first_native_user_records_exclude_metadata_and_tools() {
        let base = json!({"type":"user","uuid":"one","message":{"role":"user","content":"task"}});
        assert_eq!(canonical_user(&base).as_deref(), Some("task"));
        for (key, value) in [
            ("isMeta", json!(true)),
            ("isSidechain", json!(true)),
            ("uuid", Value::Null),
        ] {
            let mut v = base.clone();
            v[key] = value;
            assert!(canonical_user(&v).is_none(), "{v}");
        }
        let mut v = base.clone();
        v["message"]["role"] = json!("assistant");
        assert!(canonical_user(&v).is_none());
        v = base.clone();
        v["message"]["content"] = json!([{"type":"text","text":"a"},{"type":"text","text":"b"}]);
        assert_eq!(canonical_user(&v).as_deref(), Some("ab"));
        v["message"]["content"][1] = json!({"type":"tool_result","content":"b"});
        assert!(canonical_user(&v).is_none());
    }

    #[test]
    fn expected_target_checks_current_identity_and_conversation_at_each_resolution() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let core = Core::new(temp.path().join("s"), "tmux".into()).unwrap();
        let agent:Agent=serde_json::from_value(json!({"id":"first","name":"same","project_id":"p","cwd":"/","argv":["claude"],"adapter":"generic","conversation":"one"})).unwrap();
        let mut registry = Registry::default();
        registry.agents.push(agent.clone());
        let expected = json!({"agent_id":"first","harness":"claude","conversation":"one"});
        {
            let _guard = Expecting::enter(&core, "same", Some(&expected)).unwrap();
            assert_eq!(core.by_name(&registry, "same").unwrap().id, "first");
            registry.agents[0].id = "replacement".into();
            assert!(core.by_name(&registry, "same").is_err());
            registry.agents[0] = agent.clone();
            registry.agents[0].conversation = Some("new".into());
            assert!(core.by_name(&registry, "same").is_err());
            registry.agents[0] = agent;
            assert!(core.by_name(&registry, "same").is_ok());
        }
        registry.agents[0].id = "replacement".into();
        assert!(
            core.by_name(&registry, "same").is_ok(),
            "legacy request has no inherited constraint"
        );
        assert!(Expecting::enter(&core, "same", Some(&json!({"agent_id":"first"}))).is_err());
    }


    #[test]
    fn agent_on_delta_profile_aliases_preserve_the_explicit_saved_id() {
        for flag in ["--profile", "-p"] {
            let profile = vec![
                "codex-on",
                "route",
                flag,
                "profile-name",
                "resume",
                "saved-id",
            ];
            let mut r = Registry::default();
            r.agents.push(
                serde_json::from_value(json!({"id":"a", "project_id":"p", "name":"a", "cwd":"/",
                "argv":profile, "adapter":"generic", "conversation":"saved-id"}))
                .unwrap(),
            );
            assert_eq!(launch_argv(&mut r, "a").unwrap(), profile, "{flag}");
        }
    }

    #[test]
    fn agent_on_delta_relative_path_resolves_from_the_registered_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let checkout = temp.path().join("checkout");
        let registered = temp.path().join("registered");
        let task = temp.path().join("task");
        for dir in [
            checkout.join("bin"),
            checkout.join("knowledge"),
            registered.join("bin"),
            task.clone(),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        let shim = checkout.join("bin/claude-on");
        fs::write(&shim, "fixture").unwrap();
        std::os::unix::fs::symlink(shim, registered.join("bin/claude-on")).unwrap();
        fs::write(
            checkout.join("knowledge/tasks.jsonl"),
            json!({"task_id":"selected", "event":"created", "worktree":task}).to_string(),
        )
        .unwrap();
        let profile = [
            "env",
            "AGENT_ON_CHECKOUT=",
            "PATH=bin:/bin:/usr/bin",
            "claude-on",
            "--task",
            "selected",
            "route",
        ]
        .map(String::from);
        assert_eq!(
            effective_cwd(&profile, registered.to_str().unwrap()).unwrap(),
            fs::canonicalize(task).unwrap().to_string_lossy()
        );
    }

    #[test]
    fn agent_on_review_leading_options_keep_one_resume_selector() {
        let mut r = Registry::default();
        let profile = ["codex-on", "route", "--model", "model", "resume", "saved"];
        r.agents.push(
            serde_json::from_value(json!({"id":"a", "project_id":"p", "name":"a", "cwd":"/",
            "argv":profile, "adapter":"generic", "conversation":"saved"}))
            .unwrap(),
        );
        assert_eq!(launch_argv(&mut r, "a").unwrap(), profile);
        r.agents[0].argv = ["codex-on", "route", "--model"].map(String::from).to_vec();
        assert!(launch_argv(&mut r, "a").is_err());
    }

    #[test]
    fn agent_on_review_task_selection_uses_the_canonical_checkout_and_exact_id() {
        let temp = tempfile::tempdir().unwrap();
        let checkout = temp.path().join("checkout");
        let work = temp.path().join("work");
        for dir in [
            checkout.join("bin"),
            checkout.join("knowledge"),
            work.clone(),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        let shim = checkout.join("bin/claude-on");
        fs::write(&shim, "fixture").unwrap();
        let alias = temp.path().join("claude-on");
        std::os::unix::fs::symlink(&shim, &alias).unwrap();
        let ledger = checkout.join("knowledge/tasks.jsonl");
        fs::write(
            &ledger,
            format!(
                "{}\n",
                json!({"task_id":"selected", "event":"created", "worktree":work})
            ),
        )
        .unwrap();
        let mut profile = vec![
            "env".into(),
            "AGENT_ON_CHECKOUT=".into(),
            alias.to_string_lossy().into_owned(),
            "--task".into(),
            "selected".into(),
            "route".into(),
        ];
        assert_eq!(
            effective_cwd(&profile, "/parent").unwrap(),
            fs::canonicalize(work).unwrap().to_string_lossy()
        );
        profile[4] = "other".into();
        assert!(
            effective_cwd(&profile, "/parent")
                .unwrap_err()
                .to_string()
                .starts_with("launcher_task_unsupported")
        );
        fs::write(ledger, "malformed\n").unwrap();
        assert!(effective_cwd(&profile, "/parent").is_err());
    }

    #[test]
    fn agent_on_review_duplicate_rollouts_in_one_home_refuse_read_and_resume() {
        let temp = tempfile::tempdir().unwrap();
        let argv = vec![
            "env".into(),
            format!("AGENT_ON_STATE={}", temp.path().display()),
            "codex-on".into(),
            "route".into(),
        ];
        let root = temp.path().join("codex-homes/a/codex-home/sessions");
        for day in ["one", "two"] {
            let dir = root.join(day);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("rollout-fixture-saved.jsonl"),
                json!({"type":"session_meta", "payload":{"id":"saved", "cwd":"/work"}}).to_string(),
            )
            .unwrap();
        }
        let resume = require_profile_rollout(&argv, "saved");
        let read = crate::conversation::read("codex", Some("saved"), "/work", &argv);
        assert!(
            resume.is_err() && read.is_err(),
            "ambiguous files must refuse both operations"
        );
    }

    #[test]
    fn agent_on_profiles_keep_the_selected_harness_and_argument_boundary() {
        let argv = |args: &[&str]| args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for (args, expected) in [
            (&["claude-on", "provider/model"][..], "claude"),
            (
                &["codex-on", "claude-model", "--model", "anything"],
                "codex",
            ),
            (
                &[
                    "env",
                    "A=1",
                    "/bin/agent-on",
                    "launch",
                    "--harness=codex",
                    "route",
                ],
                "codex",
            ),
            (
                &[
                    "agent-on",
                    "launch",
                    "--harness",
                    "claude",
                    "route",
                    "--harness",
                    "codex",
                ],
                "claude",
            ),
            (
                &["agent-on", "launch", "--sonnet", "codex", "route"],
                "claude",
            ),
            (&["unknown-on", "--harness", "claude"], ""),
            (&["agent-on", "status", "claude"], ""),
            (&["agent-on", "launch", "--harness", "unknown", "route"], ""),
            (&["agent-on", "launch", "--dry-run", "route"], ""),
            (&["claude-on"], ""),
        ] {
            assert_eq!(super::harness(&argv(args)), expected, "{args:?}");
        }
        let mut r = Registry::default();
        for (id, args, expected) in [
            (
                "c",
                vec!["claude-on", "route"],
                vec!["claude-on", "route", "--name", "c", "--resume", "saved"],
            ),
            (
                "x",
                vec![
                    "agent-on",
                    "launch",
                    "--harness",
                    "codex",
                    "route",
                    "-m",
                    "model",
                ],
                vec![
                    "agent-on",
                    "launch",
                    "--harness",
                    "codex",
                    "route",
                    "resume",
                    "saved",
                    "-m",
                    "model",
                ],
            ),
            (
                "prompt",
                vec!["claude-on", "route", "--", "literal --resume text"],
                vec![
                    "claude-on",
                    "route",
                    "--resume",
                    "saved",
                    "--",
                    "literal --resume text",
                ],
            ),
        ] {
            let a: Agent = serde_json::from_value(json!({
                "id":id, "project_id":"p", "name":id, "cwd":"/", "argv":args,
                "adapter":"generic", "conversation":"saved"
            }))
            .unwrap();
            r.agents.push(a);
            assert_eq!(launch_argv(&mut r, id).unwrap(), expected);
        }
    }

    #[test]
    fn launcher_stores_do_not_import_native_or_ambiguous_codex_conversations() {
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("launcher");
        let home = temp.path().join("home");
        let profile = |kind: &str| {
            vec![
                "env".into(),
                format!("AGENT_ON_STATE={}", store.display()),
                format!("HOME={}", home.display()),
                format!("{kind}-on"),
                "route".into(),
            ]
        };
        let mut claude = profile("claude");
        assert_eq!(claude_home(&claude), store.join("claude-config"));
        claude.splice(4..4, ["--session-store=native".into()]);
        assert_eq!(claude_home(&claude), home.join(".claude"));
        claude.splice(5..5, ["--session-store=isolated".into()]);
        assert_eq!(claude_home(&claude), store.join("claude-config"));
        let codex = profile("codex");
        assert!(codex_home(&codex, Some("saved")).unwrap().is_none());
        let write = |base: PathBuf| {
            let sessions = base.join("sessions");
            fs::create_dir_all(&sessions).unwrap();
            fs::write(
                sessions.join("rollout-fixture-saved.jsonl"),
                json!({"type":"session_meta", "payload":{"id":"saved", "cwd":"/work"}}).to_string(),
            )
            .unwrap();
        };
        write(home.join(".codex"));
        assert!(codex_home(&codex, Some("saved")).unwrap().is_none());
        let exact = store.join("codex-homes/a/codex-home");
        write(exact.clone());
        assert_eq!(codex_home(&codex, Some("saved")).unwrap(), Some(exact));
        write(store.join("codex-homes/b/codex-home"));
        assert!(codex_home(&codex, Some("saved")).is_err());
    }

    #[test]
    fn a_session_launched_read_only_is_known_by_the_flags_of_its_harness() {
        let argv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for yes in [
            &["codex", "-s", "read-only"][..],
            &["codex", "--sandbox", "read-only", "--model", "x"],
            &["/usr/bin/codex", "--sandbox=read-only"],
            &["codex", "-c", "sandbox_mode=\"read-only\""],
            &["claude", "--permission-mode", "plan"],
            // Codex takes many -c settings: the one for the sandbox is found among them, with
            // spaces around the key, and the last word on the setting wins.
            &[
                "codex",
                "-c",
                "model_reasoning_effort=high",
                "-c",
                "sandbox_mode=read-only",
            ],
            &["codex", "-c", "sandbox_mode = \"read-only\""],
            &["codex", "--config=sandbox_mode=read-only", "--model", "x"],
            &[
                "codex",
                "--sandbox",
                "workspace-write",
                "--sandbox",
                "read-only",
            ],
            &["codex", "-s", "read-only", "--", "do the task"],
            &["env", "A=1", "claude", "--permission-mode=plan"],
        ] {
            assert!(super::read_only(&argv(yes)), "{yes:?}");
        }
        for no in [
            &["codex"][..],
            &["codex", "-s", "workspace-write"],
            &["codex", "--sandbox", "danger-full-access"],
            &["claude"],
            &["claude", "--permission-mode", "acceptEdits"],
            &["claude", "--permission-mode", "default"],
            // `-s` is OpenCode's --session, and plan is not a mode of Codex
            &["opencode", "-s", "read-only"],
            &["codex", "--permission-mode", "plan"],
            &["claude", "--sandbox", "read-only"],
            // the prompt after `--` is text, not a launch flag
            &["codex", "--", "--sandbox=read-only"],
            &["claude", "--", "--permission-mode", "plan"],
            // the last setting wins
            &[
                "codex",
                "--sandbox",
                "read-only",
                "--sandbox",
                "workspace-write",
            ],
            &[
                "codex",
                "-c",
                "sandbox_mode=read-only",
                "-c",
                "sandbox_mode=workspace-write",
            ],
            &["bash", "-c", "codex -s read-only"],
        ] {
            assert!(!super::read_only(&argv(no)), "{no:?}");
        }
    }

    #[test]
    fn a_shell_session_is_told_by_its_command_and_a_harness_or_program_is_not() {
        let argv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for shell in [
            &["bash", "-l"][..],
            &["/bin/zsh"],
            &["-bash"],
            &["env", "A=1", "fish"],
            &["/usr/bin/sh"],
        ] {
            assert!(super::is_shell(&argv(shell)), "{shell:?}");
        }
        for other in [
            &["claude"][..],
            &["codex", "--x"],
            &["sleep", "600"],
            &["python3", "bash"],
            &[],
        ] {
            assert!(!super::is_shell(&argv(other)), "{other:?}");
        }
        // Only a shell is read as what is in its foreground; any other keeps its own harness.
        let agent = |a: &[&str]| crate::Agent {
            id: "a".into(),
            project_id: "p".into(),
            name: "a".into(),
            cwd: "/".into(),
            argv: argv(a),
            adapter: String::new(),
            input_mode: "terminal-line".into(),
            conversation: None,
            protected: false,
            worktree: None,
            started_by: None,
            task: None,
            read: vec![],
            registered_at: None,
            extra: serde_json::Map::new(),
        };
        assert_eq!(super::live_harness_pid(&agent(&["claude"]), "1"), "claude");
        assert_eq!(super::live_harness_pid(&agent(&["sleep", "1"]), "1"), "");
        assert_eq!(
            super::live_harness_pid(&agent(&["bash"]), "0"),
            "",
            "no such process"
        );
    }
    #[test]
    fn prompt_pause_never_returns_early() {
        let start = std::time::Instant::now();
        super::prompt_pause(20);
        assert!(start.elapsed() >= std::time::Duration::from_millis(20));
    }

    use super::*;
    #[test]
    fn composer_filter_retains_prompt_style_and_dialog_controls_after_blank_padding() {
        for screen in [
            "» draft\n\n  Enter to confirm · Esc to cancel\n",
            "❯ draft\n\n  Enter to confirm · Esc to cancel\n",
        ] {
            let harness = if screen.starts_with('»') {
                "codex"
            } else {
                "claude"
            };
            assert_eq!(
                screen_state(harness, screen, "", &crate::context::Config::default()).status,
                "blocked"
            );
        }
        let screen = "\x1b[2m❯ draft\x1b[0m\n────\n";
        assert_eq!(
            screen_state("claude", screen, "", &crate::context::Config::default()).status,
            "working"
        );
    }
    #[test]
    fn post_paste_activity_ignores_editor_prose_and_keeps_real_controls() {
        let text = "❯ proposal\n  Do you want to trust this folder?\n────\n";
        assert_eq!(activity("", text, ""), "blocked");
        let frame = crate::composing::without_draft("claude", text);
        assert_eq!(activity("", &frame, ""), "idle");
        assert_eq!(activity("", &frame, "⠐ working"), "working");
        let dialog = format!("{text}Do you want to proceed?\n❯ 1. Yes\n  2. No\n");
        assert_eq!(
            activity("", &crate::composing::without_draft("claude", &dialog), ""),
            "blocked"
        );
    }
    #[test]
    fn screen_dialog_unknown_numbered_rows_use_guarded_keys() {
        // Synthetic wording and order mutations of the native permission frame.
        for label in [
            "Yes, tell Claude what to do next",
            "Yes, 1",
            "Yes, run it, 1",
            "Yes, and don‘t ask again for: printf *",
            "Yes, and donʼt ask again for: printf *",
            "Yes, and don’t ask again for： printf *",
            "yes, and don’t ask again for: printf *",
            "Yes,  and don’t ask again for: printf *",
            "Yes, and don’t ask again…",
            "Edit the message",
            "Summarize from here: add context (optional)",
            "Continue in a new way",
        ] {
            let screen = format!(
                "────────────────\n Bash command\n printf synthetic\n Do you want to proceed?\n   1. No\n ❯ 2. {label}\n Esc to cancel\n"
            );
            assert_eq!(screen_dialog(&screen), None, "unknown cursor copy: {label}");
            assert_eq!(activity("claude", &screen, ""), "blocked");
        }
        for screen in [
            "────────\n Pick a model\n ❯ 1. Default\n   2. Custom\n Enter to confirm · Esc to cancel\n",
            "────────\n Edit the message\n ❯ 1. Yes\n   2. No\n Esc to cancel · Tab to amend\n",
            "────────\n Bash command\n printf synthetic\n Do you want to proceed?\n ❯ 1. Yes\n   2. No\n Esc to cancel · Unknown editor control\n",
            "────────\n Bash command\n printf synthetic\n Do you want to proceed?\n ❯ 1. Yes\n   2. No\n   3. Yes\n Esc to cancel · Tab to amend\n",
        ] {
            assert_eq!(screen_dialog(screen), None, "unproven menu shape");
        }
    }
    #[test]
    fn screen_dialog_reads_a_question_without_tabs_or_descriptions() {
        let screen = "────\n☐ Color\nWhich color?\n❯ 1. Blue\n  2. Green\n  3. Type something.\n────\n  4. Chat about this\nEnter to select · ↑/↓ to navigate · Esc to cancel\n";
        let d = screen_dialog(screen).unwrap();
        assert_eq!(d.choices.len(), 3);
        assert_eq!(d.choices[0].label, "Blue");
        assert!(d.prompt.as_ref().unwrap().contains("Which color?"));
        assert_eq!(d.active_tab.as_deref(), Some("Color"));
    }
    #[test]
    fn screen_dialog_takes_the_whole_dialog_by_its_frame() {
        let claude = |cmd: &[&str]| {
            let mut s = String::from(
                "⏺ Bash(x)\n  ⎿  Waiting for permission…\n\n────────────────\n Bash command\n\n",
            );
            for l in cmd {
                s.push_str(&format!("   {l}\n"));
            }
            s + "   Run the tests\n\n Do you want to proceed?\n ❯ 1. Yes\n   2. No\n Esc to cancel · Tab to amend\n"
        };
        let text = |s: String| screen_dialog(&s).map(|d| d.text);
        // A long command keeps its first line; a mark inside the command is not the dialog's top.
        let tail = [
            "import x",
            "x.setup()",
            "x.run()",
            "x.check()",
            "print('ok')",
            "EOF",
        ];
        let long = text(claude(
            &[&["rm -rf ~/Projects; python3 - <<'EOF'"][..], &tail[..]].concat(),
        ))
        .unwrap();
        assert!(
            long.starts_with("Bash command\n\n   rm -rf ~/Projects"),
            "{long}"
        );
        assert_ne!(
            Some(long),
            text(claude(&[&["python3 - <<'EOF'"][..], &tail[..]].concat()))
        );
        assert_ne!(
            text(claude(&[
                "rm -rf ~/Projects",
                "cat <<'EOF'",
                "• note",
                "─── x",
                "> y",
                "EOF"
            ])),
            text(claude(&[
                "ls",
                "cat <<'EOF'",
                "• note",
                "─── x",
                "> y",
                "EOF"
            ]))
        );
        // An edit's whole diff, its own box included.
        let edit = |old: &str| {
            format!(
                "────────\n Edit file\n ╭────╮\n │ 10 - {old} │\n │ 11 + let a = 2; │\n │ 12   b(); │\n │ 13   c(); │\n │ 14   d(); │\n │ 15   e(); │\n │ 16   f(); │\n │ 17   g(); │\n ╰────╯\n Do you want to make this edit to x.rs?\n ❯ 1. Yes\n   2. Yes, and switch to accept edits (auto-approve file edits and common file commands) for this session (shift+tab)\n   3. No\n Esc to cancel · Tab to amend\n"
            )
        };
        let d = text(edit("let a = 1;")).unwrap();
        assert!(d.contains("10 - let a = 1;"), "{d}");
        assert_ne!(Some(d), text(edit("drop_db();")));
        // A numbered block quoted in the transcript, with the live prompt below it, is no dialog.
        assert_eq!(text("⏺ pctl session read w\n  ⎿  Do you want to proceed?\n     ❯ 1. Yes\n       2. No\n\nAllow this? (y/n)\n".into()), None);
        // The dialog's top scrolled off the screen: nothing to offer.
        assert_eq!(
            text("   x.run()\n Do you want to proceed?\n ❯ 1. Yes\n   2. No\n".into()),
            None
        );
        // A choice a phone cannot press (10 or more): nothing to offer.
        let many: String = (1..=10)
            .map(|n| format!(" {} {n}. option\n", if n == 1 { "❯" } else { " " }))
            .collect();
        assert_eq!(text(format!("────\n Pick one\n{many}")), None);
    }
    #[test]
    fn screen_dialog_starts_a_codex_approval_at_its_own_title() {
        // Codex 0.158's approval under its transcript (replayed capture, 120 columns).
        let approval = "  Would you like to run the following command?\n\n  Environment: local\n\n  Reason: May I create approved.txt in the current workspace as requested?\n\n  $ touch approved.txt\n\n› 1. Yes, proceed (y)\n  2. Yes, and don't ask again for commands that start with `touch approved.txt` (p)\n  3. No, and tell Codex what to do differently (esc)\n\n  Press enter to confirm or esc to cancel\n";
        let real = screen_dialog(&format!(
            "› Run `touch approved.txt`.\n\n• Running touch approved.txt\n\n{approval}"
        ))
        .unwrap();
        assert!(
            real.text
                .starts_with("Would you like to run the following command?")
                && real.text.contains("$ touch approved.txt"),
            "{}",
            real.text
        );
        // A look-alike title anywhere between the mark and the choices (the agent's message, the
        // command, the reason) makes it ambiguous: nothing is offered.
        for message in [
            "• I'll create the file.\n  Would you like to run the following command?\n  $ ls\n\n",
            "• hi\n  Would you like to run the following command?\n  $ ls\n\n",
        ] {
            assert_eq!(
                screen_dialog(&format!("{message}{approval}")),
                None,
                "{message}"
            );
        }
        let inside = approval.replace(
            "  $ touch approved.txt\n",
            "  $ rm -rf ~/Projects; cat <<'EOF'\n    Do you want to continue?\n    EOF\n",
        );
        assert_eq!(screen_dialog(&format!("• Running it\n\n{inside}")), None);
        // A reason that wraps onto a row of its own reading like a title.
        let reason = approval.replace(
            "Reason: May I create approved.txt in the current workspace as requested?",
            "Reason: May I create approved.txt?\n  Do you want to continue?",
        );
        assert_eq!(screen_dialog(&format!("• Running it\n\n{reason}")), None);
        // Under a transcript mark with no approval title, nothing is offered.
        assert_eq!(
            screen_dialog("• Pick one\n  please\n› 1. Yes\n  2. No\n"),
            None
        );
    }
    #[test]
    fn activity_explains_and_ignores_quoted_questions_without_input() {
        // A y/n prompt is a dialog control of its own: no input row, still blocked.
        assert_eq!(
            activity("", "Allow command `rm -rf build`? (y/n)\n", ""),
            "blocked"
        );
        for raw in [
            "The command reports permission required.\n\n  Build  model\n  tab agents  ctrl+p commands\n",
            "$ echo approve\napprove\n$ ",
        ] {
            assert_eq!(activity("", raw, ""), "idle");
        }
        let raw = "heading\n\n• Working (5s • Esc to interrupt)\n› \n";
        let v = activity_reason("", raw, "title");
        assert_eq!(v.status, activity("", raw, "title"));
        assert_eq!(v.rule, "fallback: footer \"esc to interrupt\"");
        assert_eq!(v.row, Some(3));
        assert_eq!(v.text.as_deref(), Some("• Working (5s • Esc to interrupt)"));
        assert_eq!(
            v.considered_rows.iter().map(|r| r.row).collect::<Vec<_>>(),
            [1, 3, 4]
        );
        assert_eq!(v.pane_title, "title");
        for (harness, screen, rule, row) in [
            ("claude", "✢ Vibing…\n❯ ", "spinner", 1),
            (
                "opencode",
                "╹▀▀▀\n⬝■ esc interrupt ctrl+p commands",
                "opencode footer",
                2,
            ),
            ("claude", "\x1b[90m❯ ", "dim prompt", 1),
            ("", "❯ 2. Skip", "numbered menu", 1),
            (
                "",
                "❯ \npermission required",
                "question word \"permission required\" below the last input row",
                2,
            ),
            (
                "",
                "△ Permission required\nAllow once Always allow Reject",
                "question word \"permission required\" in dialog",
                1,
            ),
        ] {
            let v = activity_reason(harness, screen, "");
            assert_eq!(v.rule, rule);
            assert_eq!(v.row, Some(row));
        }
        let title = activity_reason("", "› ", "⠧ task");
        assert_eq!(title.rule, "spinner in pane title");
        assert_eq!(title.row, None);
        let tail = activity_reason("", &format!("{}› \n", "old\n".repeat(15)), "");
        assert_eq!(tail.considered_rows.len(), 12);
        assert_eq!(tail.considered_rows[0].row, 5);
    }
    #[test]
    fn numbered_text_in_claude_input_box_is_not_a_menu() {
        // Seen live 2026-10-23: a suggested prompt starting "0." in the box
        // read as "numbered menu" and held its mail; typed "1. …" is the same box.
        let rule = format!("\x1b[38;5;244m{}", "─".repeat(60));
        // The top rule may carry the session title.
        let titled = "\x1b[38;5;244m──── fixture title ────".to_string();
        for top in [&rule, &titled] {
            for text in ["\x1b[2m0.12.0 배포는 언제쯤 가능해?", "1. fix the build"] {
                let screen = format!(
                    "⏺ 답변\n  1. 첫째\n  2. 둘째\n\n{top}\n\x1b[39m❯\u{a0}{text}\x1b[0m\n{rule}\n  claude-opus-5-5 | context 86%\n  ⏵⏵ bypass permissions on\n"
                );
                let v = activity_reason("", &screen, "");
                assert_eq!(v.status, "idle", "{top} {text}: {}", v.rule);
                assert_eq!(
                    crate::composing::draft("claude", &screen).as_deref(),
                    Some(if text.starts_with('\x1b') { "" } else { text })
                );
            }
        }
        // A permission dialog's choices sit under its question, so they stay a menu.
        let dialog = format!(
            "{rule}\n Bash command\n   rm -rf build\n Do you want to proceed?\n❯ 1. Yes\n  2. No\n\n Esc to cancel\n"
        );
        assert_eq!(activity("", &dialog, ""), "blocked");
        assert_eq!(
            activity_reason(
                "",
                "trust this folder?\n❯ 1. Yes, proceed\n  2. No, exit\n",
                ""
            )
            .status,
            "blocked"
        );
    }
    #[test]
    fn thread_lock_is_blocked_in_shared_status_and_explanation() {
        let lock = "🔒 This conversation is open in another app\nClose it there and press R to continue here.\nr retry  f fork  esc/⌃c/q exit\n";
        let reason = activity_reason("", lock, "⠋ old work");
        assert_eq!(reason.status, "blocked");
        assert_eq!(reason.rule, "codex thread open in another app");
        assert_eq!(reason.row, Some(1));
        assert_eq!(screen_status("codex", lock, ""), "blocked");
        assert_eq!(
            screen_state("codex", lock, "", &crate::context::Config::load()).status,
            "blocked"
        );
        assert_eq!(
            screen_status("codex", &format!("{lock}› Ask Codex to do anything\n"), ""),
            "idle"
        );
        assert_eq!(
            screen_status("codex", "› explain open in another app and retry\n", ""),
            "idle"
        );
    }
    #[test]
    fn r_and_f_answer_only_codexs_open_elsewhere_dialog() {
        let lock = "🔒 This conversation is open in another app\nClose it there and press R to continue here.\nr retry  f fork  esc/⌃c/q exit\n";
        assert!(lock_dialog_key("r", lock) && lock_dialog_key("f", lock));
        assert!(!lock_dialog_key("q", lock), "exit stays Escape");
        assert!(
            !lock_dialog_key("r", "› write a retry loop\n"),
            "a plain input box"
        );
        assert_eq!(key_name("r"), None, "not a key of its own");
    }
    #[test]
    fn keys_are_the_allowed_names_only() {
        for key in [
            "Escape", "Enter", "Tab", "BTab", "Up", "Down", "Left", "Right", "BSpace", "Space",
            "0", "9", "y", "n",
        ] {
            assert_eq!(key_name(key), Some(key), "{key} maps to its own tmux name");
        }
        for key in [
            "", "esc", "escape", "Y", "N", "yy", "10", "space", "Ctrl-C", "F5", "hello", "Escape ",
        ] {
            assert_eq!(key_name(key), None, "{key} is refused");
        }
    }
    #[test]
    fn opencode_footer_reads_working() {
        let head = "  ┃  Build · DeepSeek V4.1 Flash Free OpenCode\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n";
        for footer in [
            "   ⬝⬝⬝⬝⬝⬝■■ esc interrupt                                                 35.2K (18%)  ctrl+p commands\n",
            "   ■■■■■⬝⬝⬝ esc interrupt   123.5K (62%)  ctrl+p commands\n",
            "   ⬝⬝⬝⬝⬝⬝⬝⬝ esc interrupt ↓ 1 shell · 139.8K (70%)  ctrl+p commands\n",
        ] {
            assert_eq!(
                activity("opencode", &format!("{head}{footer}"), ""),
                "working",
                "{footer}"
            );
            // Coloured, as the terminal gives it.
            let colored = format!("{head}\x1b[38;5;240m{footer}\x1b[0m");
            assert_eq!(activity("opencode", &colored, ""), "working");
        }
        // Idle: no "esc interrupt" anywhere.
        let idle = "                       ┃  Build · DeepSeek V4.1 Flash Free OpenCode\n                       ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n                       …/pctl-gh-wt-panel-copy:panel/app-copy    shift+tab agents  ctrl+p commands\n  ⊙ 7 MCP /mcps                                                                         2.0.28\n";
        assert_eq!(activity("opencode", idle, ""), "idle");
        // Prose is not a footer: an answer that says it, in the last rows or above them.
        let prose =
            "  ┃ To stop it, press esc interrupt twice.\n  ┃ You can also use ctrl+p commands.\n";
        assert_eq!(activity("opencode", &format!("{idle}{prose}"), ""), "idle");
        assert_eq!(activity("opencode", &format!("{prose}{idle}"), ""), "idle");
        let old_prose = format!("  press esc interrupt to stop\n{}", "\n  line\n".repeat(6));
        assert_eq!(activity("opencode", &old_prose, ""), "idle");
        // A footer scrolled far up the screen is old.
        let stale = format!(
            "   ⬝⬝⬝■■⬝⬝⬝ esc interrupt  ctrl+p commands\n{}{idle}",
            "  more text\n".repeat(8)
        );
        assert_eq!(activity("opencode", &stale, ""), "idle");
    }
    #[test]
    fn another_harness_quoting_codex_startup_keeps_its_own_status() {
        // Codex's welcome and footer quoted in another harness's transcript (review of #298).
        let quoted = "⏺ Codex's welcome says: To get started, describe a task or try one of these commands:\n❯ \n";
        assert_eq!(screen_status("claude", quoted, "⠋ project"), "working");
        let both = "⏺ Its welcome says: To get started, describe a task.\nThe footer then says tab to queue message.\n❯ \n";
        assert_eq!(screen_status("claude", both, "project"), "idle");
    }
    #[test]
    fn codex_startup_is_read_by_place_not_by_words() {
        // Transcript rows never decide startup: Codex quoting its welcome and footer stays idle,
        // and under a spinning title it is working (review of #298, round 3).
        let quoted = "• Its welcome says: To get started, describe a task.\n  The footer then says tab to queue message.\n\n› Ask Codex to do anything\n  GPT-6.1-Sol xhigh · Context 10% used\n  ? for shortcuts\n";
        assert_eq!(screen_status("codex", quoted, "project"), "idle");
        let earlier = "• The earlier welcome says: To get started, describe a task.\n› Ask Codex to do anything\n  ? for shortcuts\n";
        assert_eq!(screen_status("codex", earlier, "⠋ project"), "working");
        // The live startup: the welcome is the first block, the status row stands right over the box.
        let live = "  >_ OpenAI Codex (v0.164.0)\n  To get started, describe a task or try one of these commands:\n• Starting MCP servers (3/11): test (0s • esc to interrupt)\n› Ask Codex to do anything\n  ? for shortcuts\n";
        assert_eq!(screen_status("codex", live, "project"), "starting");
        let menu = format!("{live}› 1. Update now\n  2. Skip\n  enter continue · esc skip\n");
        assert_eq!(screen_status("codex", &menu, "⠋ project"), "blocked");
        let turn = "To get started, describe a task.\n• Working (4s • esc to interrupt)\n› Ask Codex to do anything\n";
        assert_eq!(screen_status("codex", turn, "⠋ project"), "working");
    }
    #[test]
    fn kimi_is_recognized_by_its_executable() {
        assert_eq!(harness(&["kimi".into()]), "kimi");
        assert_eq!(
            harness(&["env".into(), "HOME=/home/user".into(), "/bin/kimi".into()]),
            "kimi"
        );
    }
    #[test]
    fn kimi_transcript_controls_are_not_current_dialogs_or_spinners() {
        for transcript in ["↵ confirm", "🌒 The moon in this example is waxing"] {
            let raw = format!(
                "● Earlier response\n{transcript}\n\n╭──────────╮\n│ >        │\n╰──────────╯\nmodel"
            );
            assert_eq!(screen_status("kimi", &raw, ""), "idle", "{transcript}");
        }
        assert_eq!(
            screen_status("kimi", "local model shell\n>>> ", ""),
            "unknown"
        );
    }
    #[test]
    fn activity_reads_the_footer() {
        assert_eq!(
            activity("", "> hi\n\n✻ Thinking… (3s · esc to interrupt)\n", ""),
            "working"
        );
        assert_eq!(
            activity("", "• Working (5s • Esc to interrupt)\n› \n", ""),
            "working"
        );
        assert_eq!(
            activity("claude", "⏺\n✢ Vibing…\n  ⎿  Tip: x\n❯ \n", "✳ t"),
            "working"
        );
        assert_eq!(
            activity("", "⏺ OK\n✻ Cogitated for 2s · done 11:53 PM\n❯ \n", "✳ t"),
            "idle"
        );
        assert_eq!(
            activity("", "› Ask Codex\n", "⠧ Remember | codex"),
            "working"
        );
        assert_eq!(
            activity("", "Do you want to proceed?\n❯ 1. Yes\n", ""),
            "blocked"
        );
        assert_eq!(
            activity("", "> \n? for shortcuts\n", "Remember | codex"),
            "idle"
        );
        let update = "Update available · 0.162.0 → 0.163.0\n› 1. Update now (runs `sh -c ...`)\n  2. Skip\n  enter continue · esc skip\n";
        assert_eq!(activity("", update, ""), "blocked");
        // Codex 0.164's startup with MCP servers (captured): starting, not a turn; and once it ends.
        let welcome = "  >_ OpenAI Codex (v0.164.0)\n  To get started, describe a task or try one of these commands:\n  /init - create an AGENTS.md file with instructions for Codex\n  /status - show current session configuration\n  /model - choose what model and reasoning effort to use\n";
        let startup = format!(
            "{welcome}• Starting MCP servers (3/11): asta, codex_apps, cua_repl, … (0s • esc to interrupt)\n› Ask Codex to do anything\n  ? for shortcuts\n"
        );
        assert_eq!(activity("codex", &startup, ""), "starting");
        let typed = format!(
            "{welcome}› Task: plan.md. Then do the task.\n  GPT-6.1-Sol xhigh · Context 0% used\n  tab to queue message\n"
        );
        assert_eq!(
            activity("codex", &typed, ""),
            "starting",
            "text waiting in the box"
        );
        let empty = format!(
            "{welcome}› Ask Codex to do anything\n  GPT-6.1-Sol xhigh · Context 0% used\n  ? for shortcuts\n"
        );
        assert_eq!(
            activity("codex", &empty, "⠋ project"),
            "starting",
            "the title spins"
        );
        assert_eq!(
            activity("codex", &empty, "project"),
            "idle",
            "started, nothing to do"
        );
        let first_turn = format!(
            "{welcome}› Task: plan.md\n• Working (0s • esc to interrupt)\n› Ask Codex to do anything\n"
        );
        assert_eq!(activity("codex", &first_turn, "⠋ project"), "working");
        // Only Codex's own live startup counts. Prose quoting its line does not override an idle
        // screen, a running turn or a menu (reviews of the first version).
        let quoted = "⏺ Codex printed \"• Starting MCP servers (3/11): asta, codex_apps, …\" while it started.\n\n❯ \n";
        assert_eq!(
            activity("codex", quoted, ""),
            "idle",
            "an idle screen quoting the line"
        );
        let turn = "• It said \"Starting MCP servers (3/11)\" at first.\n• Working (4s • esc to interrupt)\n› Ask Codex to do anything\n";
        assert_eq!(
            activity("codex", turn, ""),
            "working",
            "a running turn quoting the line"
        );
        let permission = "• Starting MCP servers (3/11) was quoted above.\nDo you want to proceed?\n› 1. Yes\n  2. No\n";
        assert_eq!(
            activity("codex", permission, ""),
            "blocked",
            "a permission menu under the quote"
        );
        let menu = format!(
            "{welcome}  Update available · 0.162.1 → 0.163.0\n› 1. Update now (runs `sh -c ...`)\n  2. Skip\n  3. Skip until next version\n  enter continue · esc skip\n"
        );
        assert_eq!(
            activity("codex", &menu, "⠋ project"),
            "blocked",
            "a menu while the title spins"
        );
        assert_eq!(
            activity(
                "",
                "• Working (0s • esc to interrupt)\n› Ask Codex to do anything\n",
                ""
            ),
            "working"
        );
        assert!(
            same_turn("idle", "starting")
                && same_turn("starting", "idle")
                && same_turn("working", "working")
        );
        assert!(!same_turn("idle", "working") && !same_turn("starting", "blocked"));
        assert_eq!(activity("", "  1. Update now\n› 2. Skip\n", ""), "blocked");
        assert_eq!(activity("", "› Ask Codex to do anything\n", ""), "idle");
        assert_eq!(activity("", "❯ 10 items left\n", ""), "idle");
        // A coloured menu row must not read as Claude's dim (working) prompt.
        assert_eq!(
            activity(
                "",
                "Do you want to proceed?\n\x1b[36m❯ 1. Yes\x1b[0m\n  2. No\n",
                ""
            ),
            "blocked"
        );
        assert_eq!(
            activity("", "\x1b[38;5;153m❯ 2. Skip\x1b[39m\n", ""),
            "blocked"
        );
        // Claude Code's folder-trust dialog (2.1.x, captured): unnumbered, coloured choices.
        let trust = " Quick safety check: Is this a project you created or one you trust?\n \x1b[38;5;153m❯\x1b[39m \x1b[38;5;153mNo,\x1b[39m \x1b[38;5;153mexit\x1b[39m\n   Yes, I trust this folder\n Enter to confirm · Esc to cancel\n";
        assert_eq!(activity("", trust, ""), "blocked");
        let no_footer = trust.replace(" Enter to confirm · Esc to cancel\n", "");
        assert_eq!(
            activity("", &no_footer, ""),
            "blocked",
            "the trust question alone"
        );
        // OpenCode's permission dialog (strings from the installed binary): Enter picks Allow once.
        let opencode = "  △ Permission required\n  ┃ bash: rm -rf build\n  Allow once   Always allow   Reject\n  enter confirm  esc reject\n";
        assert_eq!(activity("", opencode, ""), "blocked");
        // ... also when its footer still says "esc interrupt": the dialog waits for a person.
        let asking =
            format!("{opencode}   ⬝⬝⬝■■⬝⬝⬝ esc interrupt   35.2K (18%)  ctrl+p commands\n");
        assert_eq!(activity("", &asking, ""), "blocked");
        assert_eq!(
            activity(
                "",
                "  △ Permission required\n  Allow once   Always allow   Reject\n",
                ""
            ),
            "blocked"
        );
        // Prose above a free input row is not a question (an idle lead reporting "approves").
        let report = "⏺ I merge if the reviewer approves. Do you want to see the diff?\n────\n❯ \n────\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n";
        assert_eq!(activity("", report, "✳ t"), "idle");
        assert_eq!(activity("", "❯ 1. Yes\n⏺ Ran it.\n❯ \n", ""), "idle");
        assert_eq!(
            activity(
                "",
                "• Would you like to approve it? I asked.\n› Ask Codex to do anything\n",
                ""
            ),
            "idle"
        );
    }
    #[test]
    fn launch_argv_assigns_then_resumes() {
        let mut r = Registry::default();
        let mk = |id: &str, argv: &[&str]| Agent {
            registered_at: None,
            extra: Default::default(),
            id: id.into(),
            project_id: "p".into(),
            name: id.into(),
            cwd: "/".into(),
            argv: argv.iter().map(|s| s.to_string()).collect(),
            adapter: "generic".into(),
            input_mode: "terminal-line".into(),
            conversation: None,
            protected: false,
            worktree: None,
            started_by: None,
            task: None,
            read: vec![],
        };
        r.agents.push(mk("c", &["/x/claude", "--model", "m"]));
        r.agents.push(mk("x", &["codex", "-m", "g"]));
        r.agents.push(mk("o", &["claude", "--resume", "fixed"]));
        let first = launch_argv(&mut r, "c").unwrap();
        let id = r.agents[0].conversation.clone().unwrap();
        assert_eq!(
            first[3..],
            [
                "--name".to_string(),
                "c".into(),
                "--session-id".into(),
                id.clone()
            ]
        );
        assert_eq!(
            launch_argv(&mut r, "c").unwrap()[3..],
            ["--name".to_string(), "c".into(), "--resume".into(), id]
        );
        assert_eq!(launch_argv(&mut r, "x").unwrap(), ["codex", "-m", "g"]);
        r.agents[1].conversation = Some("t1".into());
        assert_eq!(
            launch_argv(&mut r, "x").unwrap(),
            ["codex", "resume", "t1", "-m", "g"]
        );
        // `env NAME=VALUE codex`: the thread goes after codex, not after env.
        r.agents.push(mk("e", &["env", "A=1", "codex", "-m", "g"]));
        r.agents[3].conversation = Some("t2".into());
        assert_eq!(
            launch_argv(&mut r, "e").unwrap(),
            ["env", "A=1", "codex", "resume", "t2", "-m", "g"]
        );
        r.agents[3].argv = ["env", "A=1", "codex", "resume", "t3"]
            .map(String::from)
            .to_vec();
        assert_eq!(launch_argv(&mut r, "e").unwrap()[3..], ["resume", "t3"]);
        // A saved ID from before the check, or written by hand, never becomes an option.
        r.agents[1].conversation = Some("--dangerously-bypass-approvals-and-sandbox".into());
        let refused = launch_argv(&mut r, "x").unwrap_err().to_string();
        assert!(refused.starts_with("conversation_unknown"), "{refused}");
        assert_eq!(
            launch_argv(&mut r, "o").unwrap(),
            ["claude", "--resume", "fixed", "--name", "o"]
        );
        assert!(r.agents[2].conversation.is_none());
    }
    #[test]
    fn claude_launch_preserves_values_shaped_like_name_flags() {
        for value in ["-n", "--name", "--name=system-prompt"] {
            let profile = vec![
                "claude",
                "--append-system-prompt",
                value,
                "--model",
                "sonnet",
                "--name",
                "old",
            ];
            let a: Agent = serde_json::from_value(json!({
                "id":"a", "project_id":"p", "name":"new", "cwd":"/",
                "argv":profile, "adapter":"generic"
            }))
            .unwrap();
            let mut r = Registry::default();
            r.agents.push(a);
            let launched = launch_argv(&mut r, "a").unwrap();
            assert!(
                launched.starts_with(&profile.iter().map(|s| s.to_string()).collect::<Vec<_>>()),
                "{launched:?}"
            );
        }
    }

    #[test]
    fn claude_launch_leaves_a_prompt_separator_untouched() {
        let profile = vec!["claude", "--resume", "saved", "--", "literal prompt"];
        let a: Agent = serde_json::from_value(json!({
            "id":"a", "project_id":"p", "name":"new", "cwd":"/",
            "argv":profile, "adapter":"generic"
        }))
        .unwrap();
        let mut r = Registry::default();
        r.agents.push(a);
        assert_eq!(launch_argv(&mut r, "a").unwrap(), profile);
    }

    #[test]
    fn opencode_gets_a_ses_id_through_the_model_wrapper() {
        let mut r = Registry::default();
        let mk = |id: &str, argv: &[&str]| Agent {
            registered_at: None,
            extra: Default::default(),
            id: id.into(),
            project_id: "p".into(),
            name: id.into(),
            cwd: "/".into(),
            argv: argv.iter().map(|s| s.to_string()).collect(),
            adapter: "generic".into(),
            input_mode: "terminal-line".into(),
            conversation: None,
            protected: false,
            worktree: None,
            started_by: None,
            task: None,
            read: vec![],
        };
        // --model stores OpenCode's config in front of the command, as session add writes it.
        r.agents.push(mk(
            "m",
            &[
                "env",
                "OPENCODE_CONFIG_CONTENT={\"model\":\"a/b\"}",
                "/x/opencode",
                "--standalone",
            ],
        ));
        r.agents.push(mk("c", &["opencode", "--continue"]));
        let conv = |r: &Registry, id: &str| {
            r.agents
                .iter()
                .find(|a| a.id == id)
                .unwrap()
                .conversation
                .clone()
        };
        let first = launch_argv(&mut r, "m").unwrap();
        let id = conv(&r, "m").unwrap();
        assert!(id.starts_with("ses_") && conversation_id(&id), "{id}");
        assert_eq!(id.len(), 30);
        assert!(id[4..16].bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(id[16..].bytes().all(|b| b.is_ascii_alphanumeric()));
        assert_eq!(
            first,
            [
                "env",
                "OPENCODE_CONFIG_CONTENT={\"model\":\"a/b\"}",
                "/x/opencode",
                "--standalone",
                "--session",
                &id
            ]
        );
        assert_eq!(
            launch_argv(&mut r, "m").unwrap()[4..],
            ["--session".to_string(), id]
        );
        // A profile that picks its own conversation is left alone, as for Claude.
        assert_eq!(
            launch_argv(&mut r, "c").unwrap(),
            ["opencode", "--continue"]
        );
        assert!(conv(&r, "c").is_none() && !conversation_unknown(&r.agents[1]));
        // `-s` picks a conversation for OpenCode but is Codex's --sandbox: no fresh start mistaken
        // for a resume, and no resume mistaken for a fresh start.
        r.agents.push(mk("s", &["codex", "-s", "workspace-write"]));
        r.agents
            .push(mk("t", &["opencode", "--session", "ses_known"]));
        assert!(conversation_unknown(&r.agents[2]));
        assert!(!conversation_unknown(&r.agents[3]));
        // An ID opencode itself reported (12 hex + 14 base62) is valid too.
        assert!(conversation_id("ses_0E0ECsa9BKTri5B3M"));
        assert!(!conversation_id("ses_x;rm -rf") && !conversation_id(""));
        // It follows --resume or --session-id on a command line, so it is never an option.
        assert!(!conversation_id("--dangerously-skip-permissions") && !conversation_id("-x"));
        assert_eq!(
            harness(&["env".into(), "A=1".into(), "opencode".into()]),
            "opencode"
        );
        assert_eq!(
            harness(&["opencode".into(), "--model=x".into()]),
            "opencode"
        );
    }
    #[test]
    fn qwen_gets_a_session_id_then_resumes_it_once_qwen_saved_it() {
        let home = tempfile::tempdir().unwrap();
        let mut r = Registry::default();
        r.agents.push(
            serde_json::from_value(json!({
                "id":"q", "project_id":"p", "name":"q", "cwd":"/", "adapter":"generic",
                "argv":["env", format!("QWEN_HOME={}", home.path().display()), "qwen", "--auth-type", "openai"],
            }))
            .unwrap(),
        );
        assert_eq!(harness(&r.agents[0].argv), "qwen");
        let first = launch_argv(&mut r, "q").unwrap();
        let id = r.agents[0].conversation.clone().unwrap();
        assert!(Uuid::parse_str(&id).is_ok(), "{id}");
        assert_eq!(first[first.len() - 2..], ["--session-id", id.as_str()]);
        // Qwen saves the chat on the first message; before that it refuses --resume, so the same
        // ID is given again.
        assert_eq!(launch_argv(&mut r, "q").unwrap(), first);
        let chats = home.path().join("projects/-my-proj/chats");
        fs::create_dir_all(&chats).unwrap();
        fs::write(chats.join(format!("{id}.jsonl")), "{}\n").unwrap();
        let resumed = launch_argv(&mut r, "q").unwrap();
        assert_eq!(resumed[resumed.len() - 2..], ["--resume", id.as_str()]);
    }
    #[test]
    fn kimi_resumes_a_real_indexed_session_and_leaves_native_selectors_alone() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let dir = root.join("sessions/session_mine");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            root.join("session_index.jsonl"),
            json!({"sessionId":"session_mine", "sessionDir":dir, "workDir":"/w"}).to_string(),
        )
        .unwrap();
        let mk = |args: Vec<String>, conversation: Option<&str>| -> Agent {
            serde_json::from_value(json!({
                "id":"k", "project_id":"p", "name":"k", "cwd":"/w", "adapter":"generic",
                "argv":args, "conversation":conversation
            }))
            .unwrap()
        };
        let profile = vec![
            "env".into(),
            format!("KIMI_CODE_HOME={}", root.display()),
            "kimi".into(),
        ];
        let mut r = Registry::default();
        r.agents.push(mk(profile.clone(), Some("session_mine")));
        let argv = launch_argv(&mut r, "k").unwrap();
        assert_eq!(argv[argv.len() - 2..], ["--session", "session_mine"]);
        for flags in [
            vec!["-S", "session_mine"],
            vec!["--session=session_mine"],
            vec!["-c"],
            vec!["--continue"],
        ] {
            let args = profile
                .iter()
                .cloned()
                .chain(flags.into_iter().map(str::to_string))
                .collect::<Vec<_>>();
            r.agents[0] = mk(args.clone(), None);
            assert!(!conversation_unknown(&r.agents[0]), "{args:?}");
            assert_eq!(launch_argv(&mut r, "k").unwrap(), args);
        }
        r.agents[0] = mk(profile, Some("session_missing"));
        assert!(
            launch_argv(&mut r, "k")
                .unwrap_err()
                .to_string()
                .contains("conversation_unknown")
        );
    }
    #[test]
    fn hermes_chat_continues_a_titled_session_it_creates_once() {
        let a = |argv: serde_json::Value| -> Agent {
            serde_json::from_value(json!({
                "id":"h", "project_id":"p", "name":"h", "cwd":"/", "argv":argv, "adapter":"generic"
            }))
            .unwrap()
        };
        let mut r = Registry::default();
        r.agents.push(a(json!(["hermes", "chat", "--yolo"])));
        assert_eq!(harness(&r.agents[0].argv), "hermes");
        let first = launch_argv(&mut r, "h").unwrap();
        let id = r.agents[0].conversation.clone().unwrap();
        assert!(id.starts_with("pctl-") && conversation_id(&id), "{id}");
        assert_eq!(
            first,
            [
                "hermes",
                "chat",
                "--yolo",
                "--continue",
                &id,
                "--create-if-missing"
            ]
        );
        assert_eq!(
            launch_argv(&mut r, "h").unwrap(),
            first,
            "the same title again"
        );
        // A profile that picks its session, or runs no chat, is left alone.
        for argv in [
            json!(["hermes", "chat", "--resume", "20261024_111734_a17b9c"]),
            json!(["hermes"]),
        ] {
            let mut r = Registry::default();
            r.agents.push(a(argv.clone()));
            assert_eq!(json!(launch_argv(&mut r, "h").unwrap()), argv);
        }
    }
    #[test]
    fn discover_codex_matches_cwd_and_skips_taken() {
        // The files below are written a moment after this clock read, and the kernel stamps file
        // times from a coarse clock that can read the second before it: `since = now()` then
        // skipped them once in a while on Linux. Five seconds back, the boundary cannot matter.
        let since = now() - 5;
        let d = tempfile::tempdir().unwrap();
        let day = d.path().join("sessions/2026/10/15");
        fs::create_dir_all(&day).unwrap();
        let meta = |id: &str, cwd: &str| {
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"cwd\":\"{cwd}\"}}}}\n"
            )
        };
        fs::write(
            day.join("rollout-other-cwd.jsonl"),
            meta("other-cwd", "/elsewhere"),
        )
        .unwrap();
        fs::write(day.join("rollout-taken.jsonl"), meta("taken", "/w")).unwrap();
        fs::write(day.join("rollout-mine.jsonl"), meta("mine", "/w")).unwrap();
        let mut r = Registry::default();
        let mut a = Agent {
            registered_at: None,
            extra: Default::default(),
            id: "a".into(),
            project_id: "p".into(),
            name: "a".into(),
            cwd: "/w".into(),
            argv: vec!["codex".into()],
            adapter: "generic".into(),
            input_mode: "native".into(),
            conversation: None,
            protected: false,
            worktree: None,
            started_by: None,
            task: None,
            read: vec![],
        };
        let mut b = a.clone();
        b.id = "b".into();
        b.conversation = Some("taken".into());
        r.agents.push(b);
        r.agents.push(a.clone());
        let mut run = Run {
            extra: Default::default(),
            id: "r".into(),
            agent_id: "a".into(),
            project_id: "p".into(),
            server_instance: "s".into(),
            session: "$1".into(),
            pane: "%1".into(),
            window: "@1".into(),
            pid: "1".into(),
            process_start: "x".into(),
            started_at: since,
            running_build: None,
            context_at_start: None,
            context_now: None,
        };
        assert_eq!(
            discover_codex(&r, &a, &run, d.path()).map(|v| v.id),
            Some("mine".into())
        );
        let born = discover_codex(&r, &a, &run, d.path())
            .unwrap()
            .creation
            .unwrap()
            .0;
        run.started_at = born + 1;
        fs::File::options()
            .write(true)
            .open(day.join("rollout-mine.jsonl"))
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(born + 2))
            .unwrap();
        assert!(
            discover_codex(&r, &a, &run, d.path()).is_none(),
            "mtime cannot make an older rollout eligible"
        );
        run.started_at = since;
        let packed = ruzstd::encoding::compress_to_vec(
            meta("compressed", "/w").as_bytes(),
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        fs::write(day.join("rollout-compressed.jsonl.zst"), packed).unwrap();
        assert_eq!(
            discover_codex(&r, &a, &run, d.path()).map(|v| v.id),
            Some("mine".into()),
            "a compressed archive cannot identify a new process"
        );
        fs::write(day.join("rollout-twin.jsonl"), meta("twin", "/w")).unwrap();
        assert_eq!(
            discover_codex(&r, &a, &run, d.path()).map(|v| v.id),
            None,
            "two candidates: unknown"
        );
        a.cwd = "/nowhere".into();
        assert!(discover_codex(&r, &a, &run, d.path()).is_none());
    }
    #[test]
    fn valid_session_name_cannot_claim_input_off_error_code() {
        let name = "pane input is off; no input sent";
        crate::validate_name(name).unwrap();
        let errors: Vec<_> = ["working", "blocked"]
            .into_iter()
            .map(|status| close_ready(name, status).unwrap_err().to_string())
            .collect();
        assert!(
            errors
                .iter()
                .all(|e| crate::error_code(e) == "operation_failed"),
            "{errors:?}"
        );
    }
    #[test]
    fn close_refuses_only_an_unsettled_session() {
        for status in ["working", "blocked"] {
            let e = close_ready("w", status).unwrap_err().to_string();
            assert!(e.starts_with("busy: ") && e.contains(status), "{e}");
        }
        for status in ["idle", "stopped", "exited", "lost", "unknown"] {
            assert!(close_ready("w", status).is_ok(), "{status}");
        }
    }
    #[test]
    fn close_checks_the_caller_before_touching_anything() {
        let mk = |id: &str, project: &str, started_by: Option<&str>| Agent {
            registered_at: None,
            extra: Default::default(),
            id: id.into(),
            project_id: project.into(),
            name: id.into(),
            cwd: "/".into(),
            argv: vec!["/bin/cat".into()],
            adapter: "generic".into(),
            input_mode: "terminal-line".into(),
            conversation: None,
            protected: false,
            worktree: None,
            started_by: started_by.map(str::to_string),
            task: None,
            read: vec![],
        };
        let r = Registry {
            agents: vec![
                mk("me", "p", None),
                mk("mate", "p", None),
                mk("ward", "q", Some("me")),
                mk("other", "q", None),
            ],
            ..Registry::default()
        };
        let (me, mate, ward, other) = (&r.agents[0], &r.agents[1], &r.agents[2], &r.agents[3]);
        assert!(
            close_caller(&r, mate, Closer::Person).is_ok(),
            "a person closes any"
        );
        assert!(
            close_caller(&r, other, Closer::Person).is_ok(),
            "a person closes another project"
        );
        assert!(
            close_caller(&r, mate, Closer::Session("me")).is_ok(),
            "same project"
        );
        assert!(
            close_caller(&r, ward, Closer::Session("me")).is_ok(),
            "the starter closes a session of another project it started"
        );
        assert!(
            close_caller(&r, me, Closer::Session("me"))
                .unwrap_err()
                .to_string()
                .contains("cannot close itself")
        );
        assert!(close_caller(&r, other, Closer::Session("me")).is_ok());
        assert!(close_caller(&r, ward, Closer::Session("mate")).is_ok());
        // an admin session closes any project's session, but not itself, and must be known
        assert!(
            close_caller(&r, other, Closer::Session("me")).is_ok(),
            "an admin session closes another project"
        );
        assert!(
            close_caller(&r, me, Closer::Session("me"))
                .unwrap_err()
                .to_string()
                .contains("cannot close itself")
        );
        assert!(
            close_caller(&r, other, Closer::Session("ghost"))
                .unwrap_err()
                .to_string()
                .starts_with("ownership_denied: ")
        );
        let e = close_caller(&r, mate, Closer::Session("ghost"))
            .unwrap_err()
            .to_string();
        assert!(
            e.starts_with("ownership_denied: ")
                && e.contains("not a session of this state")
                && e.contains("unset PCTL_AGENT_ID"),
            "{e}"
        );
    }
    #[test]
    fn a_registry_written_before_started_by_still_loads() {
        let d = tempfile::tempdir().unwrap();
        let c = Core::new(d.path().join("state"), "/does-not-exist".into()).unwrap();
        fs::create_dir_all(&c.state).unwrap();
        // The shape an older build wrote: no `started_by`.
        fs::write(
            c.state.join("registry.json"),
            r#"{"schema_version":1,"server_instance":"s","projects":[],
                "agents":[{"id":"a","project_id":"p","name":"w","cwd":"/","argv":["/bin/cat"],
                "adapter":"generic","input_mode":"terminal-line","collaboration_mode":"mailbox",
                "protected":false}],
                "runs":[]}"#,
        )
        .unwrap();
        assert_eq!(c.registry().unwrap().agents[0].started_by, None);
    }
    #[test]
    fn year_month_is_utc_civil() {
        assert_eq!(year_month(0), "1970-01");
        assert_eq!(year_month(1_792_723_144), "2026-10");
        assert_eq!(year_month(1_798_761_599), "2026-12");
        assert_eq!(year_month(1_798_761_600), "2027-01");
        assert_eq!(year_month(951_782_400), "2000-02"); // 2000-02-29 00:00:00
        assert_eq!(year_month(1_709_251_199), "2024-02"); // 2024-02-29 23:59:59
    }
    #[test]
    fn a_closed_log_past_its_cap_moves_older_records_to_months_and_drops_none() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        // 60 records, three months, 100+ bytes each; the cap holds about 10.
        let months = [1_790_000_000_u64, 1_793_000_000, 1_796_000_000];
        let lines: Vec<String> = (0..60)
            .map(|i| {
                json!({"name": format!("w{i}"), "closed_at": months[i / 20] + i as u64,
                       "outcome": "accepted", "pad": "x".repeat(60)})
                .to_string()
            })
            .collect();
        for l in &lines {
            append_closed(state, l, 1500).unwrap();
        }
        let recent = fs::read_to_string(state.join("closed.jsonl")).unwrap();
        assert!(recent.len() <= 1500 && !recent.is_empty());
        let mut all = vec![];
        let mut files: Vec<_> = fs::read_dir(state.join("closed"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        files.sort();
        assert_eq!(files, ["2026-09.jsonl", "2026-10.jsonl", "2026-11.jsonl"]);
        for f in &files {
            let text = fs::read_to_string(state.join("closed").join(f)).unwrap();
            for l in text.lines() {
                let at = serde_json::from_str::<Value>(l).unwrap()["closed_at"]
                    .as_u64()
                    .unwrap();
                assert_eq!(
                    &format!("{}.jsonl", year_month(at)),
                    f,
                    "a record sits in its month"
                );
                all.push(l.to_string());
            }
        }
        all.extend(recent.lines().map(String::from));
        assert_eq!(
            all, lines,
            "every record is in the archive or the recent file, in order"
        );
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(state.join("closed"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(state.join("closed.jsonl"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    #[test]
    fn a_line_without_closed_at_is_archived_as_unknown() {
        let dir = tempfile::tempdir().unwrap();
        append_closed(dir.path(), "not json", 40).unwrap();
        append_closed(
            dir.path(),
            &json!({"closed_at": 1_792_723_144_u64, "pad": "x".repeat(60)}).to_string(),
            40,
        )
        .unwrap();
        append_closed(
            dir.path(),
            &json!({"closed_at": 1_792_723_145_u64, "pad": "x".repeat(60)}).to_string(),
            40,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("closed/unknown.jsonl")).unwrap(),
            "not json\n"
        );
    }
    fn shell_end(c: &Core, note: Option<&str>, outcome: Option<&str>) -> Result<Value> {
        let action = crate::action::Action::SessionEnd {
            name: "w".into(),
            note: note.map(Into::into),
            outcome: outcome.map(Into::into),
            run: None,
        };
        crate::action::do_action(c, &crate::action::Actor::Shell, action).into_result()
    }
    #[test]
    fn last_close_notice_waits_for_documents_shown_outside_the_session() {
        let d = tempfile::tempdir().unwrap();
        let c = Core::new(d.path().join("s"), "/does-not-exist".into()).unwrap();
        let p = c.register_project("p", d.path()).unwrap();
        c.register_agent(&p.id, "w", d.path(), vec!["/bin/cat".into()], "generic")
            .unwrap();
        let file = d.path().join("note.md");
        fs::write(&file, "# Listed report\n").unwrap();
        let doc = c.doc_show(&file, None, None, Some("p"), None).unwrap();
        let answer = shell_end(&c, None, None).unwrap();
        assert!(
            answer["project_notice"]
                .as_str()
                .unwrap()
                .contains("once its listed documents are marked done"),
            "{answer}"
        );
        assert!(c.remove_project("p").is_err());
        c.doc_done(&doc.id, Some(&p.id), None).unwrap();
        c.remove_project("p").unwrap();
    }
    #[test]
    fn close_of_a_stopped_plain_session_prints_the_record_it_keeps() {
        let d = tempfile::tempdir().unwrap();
        let c = Core::new(d.path().join("state"), "/does-not-exist".into()).unwrap();
        let p = c.register_project("p", d.path()).unwrap();
        let a = c
            .register_agent(&p.id, "w", d.path(), vec!["/bin/cat".into()], "generic")
            .unwrap();
        let mut r = c.registry().unwrap();
        r.agents[0].conversation = Some("conv-1".into());
        c.save(&r).unwrap();
        assert!(
            shell_end(&c, None, Some("fine"))
                .unwrap_err()
                .to_string()
                .contains("outcome must be one of")
        );
        let record = shell_end(&c, Some("handover done"), Some("accepted")).unwrap();
        assert_eq!(record["name"], "w");
        assert_eq!(record["project"], "p");
        let cwd = fs::canonicalize(d.path()).unwrap();
        assert_eq!(record["cwd"], cwd.to_string_lossy().as_ref());
        assert_eq!(record["argv"], json!(["/bin/cat"]));
        assert_eq!(record["harness"], "");
        assert_eq!(record["conversation"], "conv-1");
        assert_eq!(record["branch"], Value::Null);
        assert_eq!(record["done"], json!(["removed"]));
        assert_eq!(record["branch_kept"], Value::Null);
        assert_eq!(record["reason"], Value::Null);
        assert_eq!(record["note"], "handover done");
        assert_eq!(record["outcome"], "accepted");
        let (start, end) = (record["started_at"].as_u64(), record["closed_at"].as_u64());
        assert!(start.is_some() && start <= end, "{record}");
        assert!(!c.registry().unwrap().agents.iter().any(|x| x.id == a.id));
        assert_eq!(record["task"], Value::Null);
        assert_eq!(record["read"], json!([]));
        // No STATE.md in the project root: the size line says so.
        assert_eq!(record["progress_file"], Value::Null);
        assert_eq!(record["progress_kb"], Value::Null);
        let mut kept = record.clone();
        let kept_map = kept.as_object_mut().unwrap();
        kept_map.remove("progress_file");
        kept_map.remove("progress_kb");
        assert_eq!(kept_map.remove("project_empty"), Some(json!(true)));
        assert_eq!(
            kept_map.remove("project_notice"),
            Some(json!(
                "Project 'p' is now empty; remove it with: pctl project remove 'p'"
            ))
        );
        let log = fs::read_to_string(c.state.join("closed.jsonl")).unwrap();
        assert_eq!(serde_json::from_str::<Value>(log.trim_end()).unwrap(), kept);
        assert!(
            shell_end(&c, Some(&"x".repeat(501)), None)
                .unwrap_err()
                .to_string()
                .contains("500")
        );
    }
    #[test]
    fn start_packet_resolves_against_the_cwd_and_names_every_document() {
        let d = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(d.path()).unwrap();
        fs::create_dir(base.join("docs")).unwrap();
        fs::write(base.join("task.md"), "t").unwrap();
        fs::write(base.join("docs/a.md"), "a").unwrap();
        fs::write(base.join("b.md"), "b").unwrap();
        let task = base.join("task.md").display().to_string();
        let p = StartPacket::resolve(&base, Path::new("task.md"), &[]).unwrap();
        assert_eq!(p.task, Some(task.clone()));
        assert_eq!(p.prompt(), format!("Task: {task}. Then do the task."));
        let reads = [PathBuf::from("docs/a.md"), base.join("b.md")];
        let p = StartPacket::resolve(&base, Path::new("./docs/../task.md"), &reads).unwrap();
        assert_eq!(
            p.prompt(),
            format!(
                "Task: {task}. Read first: {}, {}. Then do the task.",
                base.join("docs/a.md").display(),
                base.join("b.md").display()
            )
        );
    }
    #[test]
    fn a_tasks_first_prompt_says_where_notes_go_recall_first_and_note_results() {
        let d = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(d.path()).unwrap();
        fs::write(base.join("task.md"), "t").unwrap();
        let mut p = StartPacket::resolve(&base, Path::new("task.md"), &[]).unwrap();
        p.notes = Some("/p/AGENTS.docs/notes.md".into());
        let text = p.prompt();
        assert!(text.contains("Project notes: /p/AGENTS.docs/notes.md. Recall first: pctl recall <words>. Note results and decisions: pctl note \"<line>\" --kind result. Then do the task."), "{text}");
        let contract = text.len()
            - format!(
                "Task: {}. Then do the task.",
                base.join("task.md").display()
            )
            .len();
        assert!(contract <= 200, "the contract is {contract} bytes");
    }
    #[test]
    fn start_packet_refuses_missing_paths_and_a_folder_as_task() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("task.md"), "t").unwrap();
        let err = |task: &str, read: &[&str]| {
            let read: Vec<PathBuf> = read.iter().map(PathBuf::from).collect();
            format!(
                "{:#}",
                StartPacket::resolve(d.path(), Path::new(task), &read).unwrap_err()
            )
        };
        assert!(err("nope.md", &[]).contains("--task nope.md does not exist"));
        assert!(err("task.md", &["gone.md"]).contains("--read gone.md does not exist"));
        assert!(err(".", &[]).contains("is not a file"));
        fs::write(d.path().join("line\nbreak.md"), "x").unwrap();
        assert!(err("line\nbreak.md", &[]).contains("control character"));
    }
    #[test]
    fn state_budget_reads_the_context_section_only() {
        assert_eq!(state_budget("[context]\nstate_budget_kb = 12\n"), Some(12));
        assert_eq!(
            state_budget("[context]\nstate_budget_kb = \"8\" # kb\n"),
            Some(8)
        );
        assert_eq!(state_budget("[other]\nstate_budget_kb = 12\n"), None);
        assert_eq!(state_budget("[context]\nstate_budget_kb = lots\n"), None);
        assert_eq!(state_budget(""), None);
    }
    #[test]
    fn progress_prefers_agents_docs_and_says_tidy_only_over_the_budget() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        assert_eq!(
            progress_fields(root, Some(1)),
            json!({"progress_file": null, "progress_kb": null})
        );
        fs::write(root.join("STATE.md"), vec![b'x'; 1025]).unwrap();
        assert_eq!(
            progress_fields(root, None),
            json!({"progress_file": root.join("STATE.md"), "progress_kb": 2})
        );
        fs::create_dir(root.join("AGENTS.docs")).unwrap();
        let state = root.join("AGENTS.docs/STATE.md");
        fs::write(&state, vec![b'x'; 3 * 1024]).unwrap();
        assert_eq!(progress_fields(root, Some(3))["tidy"], Value::Null);
        let v = progress_fields(root, Some(2));
        assert_eq!(v["progress_file"], json!(state));
        assert_eq!(v["progress_kb"], 3);
        assert_eq!(
            v["tidy"],
            json!(format!(
                "{} is 3 KB; move finished rows to its history",
                state.display()
            ))
        );
    }
    #[test]
    fn a_rollout_whose_id_looks_like_an_option_is_not_adopted() {
        let d = tempfile::tempdir().unwrap();
        let id = "--dangerously-bypass-approvals-and-sandbox";
        let path = d.path().join(format!("rollout-2026-{id}.jsonl"));
        fs::write(
            &path,
            format!(r#"{{"type":"session_meta","payload":{{"id":"{id}","cwd":"/fixture"}}}}"#),
        )
        .unwrap();
        assert!(codex_rollout(path).is_none());
    }
    #[test]
    fn rollout_creation_refuses_replacement_of_the_parsed_file() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("rollout-one.jsonl");
        fs::write(
            &path,
            r#"{"type":"session_meta","payload":{"id":"one","cwd":"/fixture"}}"#,
        )
        .unwrap();
        let rollout = codex_rollout(path.clone()).unwrap();
        assert!(rollout_creation(&rollout).is_some());
        fs::rename(&path, d.path().join("original-rollout")).unwrap();
        fs::write(
            &path,
            r#"{"type":"session_meta","payload":{"id":"one","cwd":"/fixture"}}"#,
        )
        .unwrap();
        assert_ne!(
            rollout.file.metadata().unwrap().ino(),
            fs::metadata(&path).unwrap().ino()
        );
        assert!(
            rollout_creation(&rollout).is_none(),
            "a fresh replacement cannot supply evidence for the file parsed earlier"
        );
        assert!(
            checked_codex_pick(vec![rollout]).is_none(),
            "winner identity is checked again at the end of the scan"
        );
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_birth_parser_requires_positive_time_and_the_open_file_identity() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("file");
        fs::write(&path, "fixture").unwrap();
        let metadata = fs::metadata(&path).unwrap();
        let valid = format!("123 {} {}\n", metadata.dev(), metadata.ino());
        assert_eq!(parse_file_birth(&valid, &metadata), Some(123));
        for text in [
            String::new(),
            "123".into(),
            format!("0 {} {}", metadata.dev(), metadata.ino()),
            format!("-1 {} {}", metadata.dev(), metadata.ino()),
            format!("123 {} {}", metadata.dev(), metadata.ino() + 1),
            format!("123 {} {} extra", metadata.dev(), metadata.ino()),
        ] {
            assert!(parse_file_birth(&text, &metadata).is_none(), "{text}");
        }
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_birth_query_uses_the_held_file_not_a_replacement_path() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("file");
        fs::write(&path, "fixture").unwrap();
        let file = fs::File::open(&path).unwrap();
        let original = file.metadata().unwrap();
        fs::rename(&path, d.path().join("held-original")).unwrap();
        fs::write(&path, "replacement").unwrap();
        let replacement = fs::metadata(&path).unwrap();
        assert!(
            linux_file_birth(&file, &original).is_some(),
            "release Linux fixture requires verifiable filesystem birth time"
        );
        assert!(linux_file_birth(&file, &replacement).is_none());
    }
}
