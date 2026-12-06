//! Messages held while a session waits for a human decision or the person composes a draft.
//!
//! One folder per recipient under `<state>/tell/queue/` (0700), one file per message (0600, named
//! by time, so the order is the name order). There is no daemon: whoever reads the session's status
//! (`session list` — the app polls it —, `session get`, `session wait`) or tells it something calls
//! [`deliver`], which types the kept messages in, in order, once each, through the shared prompt guard
//! (same run, never into a dialog). A message whose run changed, or one that was being sent when
//! the sender died, moves to `<state>/tell/dropped/` with the reason and is counted by
//! `tell_dropped` in `session get`; nothing is discarded silently.
use crate::{Core, session::PromptSend};
use anyhow::{Context, Result};
use fs2::FileExt;
use serde_json::{Value, json};
use std::{
    fs, io,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        io::{AsRawFd, FromRawFd},
        process::CommandExt,
    },
    path::{Path, PathBuf},
};

/// A name as a folder name: letters, digits, `-` and `_` stay, everything else is `%XX`.
fn folder(name: &str) -> String {
    name.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}
fn queue_dir(state: &Path, name: &str) -> PathBuf {
    state.join("tell").join("queue").join(folder(name))
}
/// Why a kept message to a shell session was not typed: its agent quit.
const NO_AGENT: &str = "no_agent: the session runs a shell now, the agent that was in front of it is gone; nothing was typed";

fn dropped_dir(state: &Path, name: &str) -> PathBuf {
    state.join("tell").join("dropped").join(folder(name))
}
fn count(dir: &Path, ext: &str) -> usize {
    fs::read_dir(dir).map_or(0, |d| {
        d.flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == ext))
            .count()
    })
}

/// Messages waiting for this session.
pub fn len(state: &Path, name: &str) -> usize {
    count(&queue_dir(state, name), "json") + count(&queue_dir(state, name), "sending")
}
/// What the tell folders of a session hold, read once: the queue's files (messages, ones being
/// sent, strays) and everything in the dropped folder. Filesystem errors are unknown, never empty.
struct Folders {
    queue: Vec<String>,
    dropped: Vec<String>,
}
fn folders(state: &Path, name: &str) -> anyhow::Result<Folders> {
    let mut queue = Vec::new();
    match fs::read_dir(queue_dir(state, name)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let n = entry.file_name();
                // The queue folder is ours: a temp of the writer, or of the old one (`<id>.tmp`).
                if n == ".lock" || crate::atomic::is_old_temp(&n.to_string_lossy()) {
                    continue;
                }
                queue.push(
                    n.into_string()
                        .map_err(|_| anyhow::anyhow!("unreadable tell queue filename"))?,
                );
            }
        }
    }
    queue.sort();
    let mut dropped = Vec::new();
    match fs::read_dir(dropped_dir(state, name)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
        Ok(entries) => {
            for entry in entries {
                dropped.push(
                    entry?
                        .file_name()
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("unreadable tell dropped filename"))?,
                );
            }
        }
    }
    dropped.sort();
    Ok(Folders { queue, dropped })
}
/// Strict metadata-only queue read for refresh observation; filesystem errors are unknown.
/// `session get`, the manual refresh and the automatic one all decide from this one reading.
///
/// A refresh waits for `pending` messages, and for what is `unresolved`: a delivery in flight (a
/// file in the queue that is not a plain message) or the mixed/cleanup record of `run` (a refused
/// paste that may still sit in, or paint late into, the composer: `tell_mixed` in `session get`).
/// Dropped messages never hold a refresh: that delivery is over (`dropped` counts them).
pub(crate) fn observation(state: &Path, name: &str, run: Option<&str>) -> anyhow::Result<Value> {
    let f = folders(state, name)?;
    let in_flight = f.queue.iter().any(|f| !f.ends_with(".json"));
    let mixed = run.is_some_and(|run| mixed(state, name, run));
    Ok(json!({"pending":f.queue.len(),"unresolved":in_flight || mixed,"files":f.queue}))
}
/// The most a refusal or a status read will take from one tell file's text, and of one word
/// taken from it (a sender or a reason is anyone's text: no control characters, bounded length).
const READ_BYTES: u64 = 64 * 1024;
const WORD_CHARS: usize = 64;
fn word(text: &str) -> String {
    let clean: String = text
        .chars()
        .map(|c| if c.is_control() { '_' } else { c })
        .take(WORD_CHARS)
        .collect();
    if text.chars().count() > WORD_CHARS {
        clean + "…"
    } else {
        clean
    }
}
/// A bounded status preview; recovery must read the complete claim, including JSON escapes.
fn read_small(path: &Path) -> Value {
    use std::io::Read;
    let mut text = String::new();
    fs::File::open(path)
        .and_then(|f| f.take(READ_BYTES).read_to_string(&mut text))
        .ok()
        .and_then(|_| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null)
}
/// What the tell folders of a session hold, one entry per file, and whether it `blocks_refresh`:
/// `kind` is `queued` (waiting), `sending` (in flight or cut short), `stray` (a file that is none
/// of these), `mixed` (the run's mixed/cleanup record) or `dropped` (moved out with a `reason`;
/// terminal, never blocks). With the file's `path`, `age_secs` and, when its text says, `sender`
/// (`session@host` from its sender line, else the host), `receipt` and `reason`, cleaned and
/// cut to a short word. The same facts as [`observation`].
///
/// At most `limit` files of each folder are listed and opened, and at most [`READ_BYTES`] of each
/// are read (a long-standing pile of dropped ones, or one huge file, must not make every status
/// poll read them all). `dropped` false leaves the dropped folder out, for what only a blocking
/// hold needs.
pub(crate) fn holds(
    state: &Path,
    name: &str,
    run: Option<&str>,
    limit: usize,
    dropped: bool,
) -> anyhow::Result<Vec<Value>> {
    let f = folders(state, name)?;
    let (queue, dropped_dir) = (queue_dir(state, name), dropped_dir(state, name));
    let now = std::time::SystemTime::now();
    let one = |dir: &Path, file: &str, kind: &str| {
        let path = dir.join(file);
        let item = read_small(&path);
        let age = item["accepted_at"]
            .as_u64()
            .map(|at| crate::now().saturating_sub(at))
            .or_else(|| {
                let at = fs::metadata(&path).and_then(|m| m.modified()).ok()?;
                Some(now.duration_since(at).unwrap_or_default().as_secs())
            });
        let kind = match (kind, path.extension().and_then(|e| e.to_str())) {
            ("queue", Some("json")) => "queued",
            ("queue", Some("sending")) => "sending",
            ("dropped", _) => "dropped",
            _ => "stray",
        };
        let mut v = json!({"kind":kind,"id":Path::new(file).file_stem().map(|s| s.to_string_lossy()),
            "path":path,"age_secs":age,"blocks_refresh":kind != "dropped"});
        // Who sent it: the session and computer its sender line names, else the computer alone.
        let origin = &item["log_origin"];
        let line = item["text"]
            .as_str()
            .and_then(|t| t.find(']').map(|end| &t[..=end]))
            .and_then(crate::tell::parse_line);
        match (
            line,
            origin["sender_host"].as_str().filter(|h| !h.is_empty()),
        ) {
            (Some((session, host)), _) => {
                v["sender_session"] = json!(word(&session));
                v["sender"] = json!(format!("{}@{}", word(&session), word(&host)));
            }
            (None, Some(host)) => v["sender"] = json!(word(host)),
            _ => {}
        }
        if let Some(receipt) = origin["receipt"].as_str().filter(|r| !r.is_empty()) {
            v["receipt"] = json!(word(receipt));
        }
        if let Some(reason) = item["reason"].as_str() {
            v["reason"] = json!(word(reason));
        }
        if kind == "sending" {
            let error = read_small(&claim_error_file(state, name, &path));
            if error["path"] == json!(path)
                && let Some(reason) = error["reason"].as_str()
            {
                v["reason"] = json!(word(reason));
                v["recovery_error"] = json!(true);
            }
        }
        v
    };
    let mut items: Vec<Value> = f
        .queue
        .iter()
        .take(limit)
        .map(|file| one(&queue, file, "queue"))
        .collect();
    if run.is_some_and(|run| mixed(state, name, run)) {
        let path = mixed_file(state, name);
        let age = fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .map(|at| now.duration_since(at).unwrap_or_default().as_secs());
        items.push(
            json!({"kind":"mixed","id":folder(name),"path":path,"age_secs":age,
            "blocks_refresh":true,
            "reason":"a refused or mixed paste may still be in the composer (tell_mixed)"}),
        );
    }
    if dropped {
        items.extend(
            f.dropped
                .iter()
                .take(limit)
                .map(|file| one(&dropped_dir, file, "dropped")),
        );
    }
    Ok(items)
}
fn age_words(secs: u64) -> String {
    match secs {
        0..=89 => format!("{secs}s"),
        90..=5399 => format!("{}m", secs / 60),
        5400..=172_799 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}
/// One line for a refusal: what holds the session, since when, and the command that shows it.
/// `None` when nothing does (dropped messages never do). Errors when the folders cannot be read
/// (unknown holds).
pub(crate) fn hold_line(
    state: &Path,
    name: &str,
    run: Option<&str>,
) -> anyhow::Result<Option<String>> {
    let items = holds(state, name, run, usize::MAX, false)?;
    if items.is_empty() {
        return Ok(None);
    }
    let count = |kind: &str| items.iter().filter(|i| i["kind"] == kind).count();
    let parts: Vec<String> = [
        ("queued", "queued"),
        ("sending", "in flight or cut short while sending"),
        (
            "mixed",
            "mixed/cleanup record (a paste may still be in the composer)",
        ),
        ("stray", "unreadable"),
    ]
    .iter()
    .filter(|(kind, _)| count(kind) > 0)
    .map(|(kind, what)| format!("{} {what}", count(kind)))
    .collect();
    // The oldest is the one that has been waiting longest; its age and sender stand for the rest.
    let first = items
        .iter()
        .max_by_key(|i| i["age_secs"].as_u64())
        .unwrap_or(&items[0]);
    let mut line = format!(
        "{} tell hold(s) for {name}: {}",
        items.len(),
        parts.join(", ")
    );
    if let Some(age) = first["age_secs"].as_u64() {
        line += &format!("; oldest {} ago", age_words(age));
    }
    if let Some(sender) = first["sender"].as_str() {
        line += &format!(" from {sender}");
    }
    if let Some(error) = items
        .iter()
        .find(|i| i["recovery_error"] == true)
        .or_else(|| items.iter().find(|i| i["kind"] == "sending"))
    {
        let path: String = error["path"]
            .as_str()
            .unwrap_or("unknown")
            .chars()
            .map(|c| if c.is_control() { '_' } else { c })
            .collect();
        line += &format!(
            "; {}: {path}",
            error["reason"].as_str().unwrap_or("in-flight claim")
        );
    }
    Ok(Some(format!(
        "{line}; `pctl session get {name}` lists them (tell_holds) and their folders under {}",
        state.join("tell").display()
    )))
}
/// Messages that could not be delivered (see the module text).
pub fn dropped(state: &Path, name: &str) -> usize {
    count(&dropped_dir(state, name), "json")
}

fn private_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}
fn write_private(file: &Path, body: &str) -> io::Result<()> {
    crate::atomic::write(file, body.as_bytes(), 0o600, crate::atomic::Flush::File)
}

#[cfg(test)]
pub(crate) fn push(state: &Path, name: &str, run: &str, text: &str) -> io::Result<usize> {
    push_entry(state, name, run, text, "blocked", false, None)?;
    Ok(len(state, name))
}

// Blocked tells distinguish a publication failure from a target/activity refusal.
#[derive(Debug)]
pub(crate) struct PublicationError(io::Error);
impl std::fmt::Display for PublicationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for PublicationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// Validate and publish one exact-run entry under registry; release it before any drain.
pub(crate) fn enqueue(
    core: &Core,
    name: &str,
    run: &str,
    text: &str,
    hold: &str,
    idle_only: bool,
    turn: Option<&str>,
) -> Result<PathBuf> {
    enqueue_with_origin(core, name, run, text, hold, (idle_only, turn), None)
}
pub(crate) fn enqueue_with_origin(
    core: &Core,
    name: &str,
    run: &str,
    text: &str,
    hold: &str,
    options: (bool, Option<&str>),
    origin: Option<&crate::tell::LogOrigin>,
) -> Result<PathBuf> {
    let (idle_only, turn) = options;
    let _lock = core.lock()?;
    let r = core.registry()?;
    let agent = core.by_name(&r, name)?;
    crate::ensure_terminal_input(&r, &agent.id)?;
    core.guard(&r, &agent.id, run, true)?;
    core.refresh_event_locked(&r, &agent.id, run, "queue")?;
    if matches!(turn, Some("first" | "resumed_first")) {
        let _ = prepare_turn(&core.state, run);
        if crate::session::harness(&agent.argv) == "claude"
            && !agent.argv.iter().any(|arg| arg == "--")
        {
            let _ = change_turn(&core.state, run, |turn| turn["name_watch"] = json!(false));
        }
    } else if turn == Some("after") {
        turn_state(&core.state, run).context("first-turn observation unavailable")?;
    }
    Ok(push_entry_with_origin(
        &core.state,
        name,
        run,
        text,
        hold,
        (idle_only, turn),
        origin,
    )
    .map_err(PublicationError)?)
}
#[cfg(test)]
fn push_entry(
    state: &Path,
    name: &str,
    run: &str,
    text: &str,
    hold: &str,
    idle_only: bool,
    turn: Option<&str>,
) -> io::Result<PathBuf> {
    push_entry_with_origin(state, name, run, text, hold, (idle_only, turn), None)
}
fn push_entry_with_origin(
    state: &Path,
    name: &str,
    run: &str,
    text: &str,
    hold: &str,
    options: (bool, Option<&str>),
    origin: Option<&crate::tell::LogOrigin>,
) -> io::Result<PathBuf> {
    // This applies to every queue producer, including non-CLI callers, before publication.
    if text.len() > 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "tell message exceeds 1048576 bytes; nothing queued or typed",
        ));
    }
    let (idle_only, turn) = options;
    let dir = queue_dir(state, name);
    private_dir(&dir)?;
    let accepted = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let nanos = accepted.as_nanos();
    let file = dir.join(format!(
        "{nanos:040}-{}-{}.json",
        std::process::id(),
        crate::id()
    ));
    let mut item = json!({"run":run,"text":text,"hold":hold,
        "accepted_at":accepted.as_secs(), "idle_only":idle_only, "turn":turn,
        "hermes_wait":matches!(hold, "hermes_ready" | "hermes_turn"),
        "hermes_wait_paused":hold == "hermes_turn",
        "hermes_wait_elapsed":0,
        "held_since":if matches!(hold, "typing" | "hermes_ready") {Some(crate::now())} else {None}});
    item["log_origin"] = json!(
        origin
            .cloned()
            .unwrap_or_else(crate::tell::LogOrigin::from_caller)
    );
    if let Some(expected) = crate::session::expected_session(state, name) {
        item["expected"] = expected;
    }
    crate::poh::tasks::bind_notice(&mut item).map_err(io::Error::other)?;
    write_private(&file, &item.to_string())?;
    Ok(file)
}
fn turn_file(state: &Path, run: &str) -> PathBuf {
    state
        .join("tell/turns")
        .join(format!("{}.json", folder(run)))
}
fn turn_lock(state: &Path, run: &str) -> Result<fs::File> {
    let path = turn_file(state, run);
    private_dir(path.parent().context("missing turn directory")?)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path.with_extension("lock"))?;
    anyhow::ensure!(
        crate::lock_within(&file, std::time::Duration::from_secs(5))?,
        "turn observation lock timed out"
    );
    Ok(file)
}
pub(crate) fn turn_state(state: &Path, run: &str) -> Option<Value> {
    entry(&turn_file(state, run)).filter(|v| v["run"] == run)
}
fn change_turn(state: &Path, run: &str, change: impl FnOnce(&mut Value)) -> Result<()> {
    let _lock = turn_lock(state, run)?;
    if let Some(mut turn) = turn_state(state, run) {
        let before = turn.clone();
        change(&mut turn);
        if before != turn {
            write_private(&turn_file(state, run), &turn.to_string())?;
        }
    }
    Ok(())
}
fn prepare_turn(state: &Path, run: &str) -> Result<()> {
    let _lock = turn_lock(state, run)?;
    write_private(
        &turn_file(state, run),
        &json!({"run":run,"armed":false,
        "delivered":false,"seen_working":false,"native_started":false,"complete":false})
        .to_string(),
    )?;
    Ok(())
}
pub(crate) fn arm_turn(state: &Path, run: &str, text: &str, working: bool) -> Result<()> {
    change_turn(state, run, |turn| {
        if turn["armed"] != true {
            turn["armed"] = json!(true);
            turn["armed_at"] = json!(crate::now());
            turn["text"] = json!(text);
            turn["prior_working"] = json!(working);
        }
    })
}
/// Caller holds the registry lock across the screen observation and this update.
pub(crate) fn observe_turn(state: &Path, run: &str, status: &str) -> Result<()> {
    if turn_state(state, run).is_none() {
        return Ok(());
    }
    change_turn(state, run, |turn| {
        if turn["armed"] == true && turn["delivered"] == true && turn["complete"] != true {
            if status == "working" && turn["prior_working"] != true {
                turn["seen_working"] = json!(true);
            } else if status == "idle" {
                if turn["prior_working"] == true {
                    turn["prior_working"] = json!(false);
                } else if turn["seen_working"] == true {
                    turn["complete"] = json!(true);
                }
            }
        }
    })
}
/// The validated Claude hook path supplies the run and whether Stop was accepted.
pub(crate) fn turn_hook(state: &Path, run: &str, event: &Value, stopped: bool) -> Result<()> {
    if event["hook_event_name"] != "UserPromptSubmit" && !stopped {
        return Ok(());
    }
    if turn_state(state, run).is_none() {
        return Ok(());
    }
    change_turn(state, run, |turn| {
        if turn["armed"] == true && turn["complete"] != true {
            if event["hook_event_name"] == "UserPromptSubmit" && event["prompt"] == turn["text"] {
                turn["native_started"] = json!(true);
                turn["prior_working"] = json!(false);
            } else if stopped && turn["native_started"] == true {
                turn["complete"] = json!(true);
            }
        }
    })
}
pub(crate) fn turn_terminal(turn: &Value) -> Option<&'static str> {
    if turn["failed"].is_string() && turn["name_watch"] != false {
        Some("first task delivery failed or is unknown; native rename was not submitted")
    } else if turn["armed"] == true
        && turn["name_watch"] != false
        && turn["seen_working"] != true
        && turn["native_started"] != true
        && turn["complete"] != true
        && turn["armed_at"]
            .as_u64()
            .is_some_and(|at| crate::now().saturating_sub(at) >= 30)
    {
        Some("first turn unresolved after 30 seconds; native rename was not submitted")
    } else {
        None
    }
}
pub(crate) fn turn_reason(turn: &Value) -> &'static str {
    if turn["complete"] == true && turn["delivered"] == true {
        "first turn finished; native name still queued for an idle read"
    } else if turn["armed"] != true || turn["delivered"] != true {
        "waiting for first task delivery evidence; native name still queued"
    } else if turn["seen_working"] == true || turn["native_started"] == true {
        "waiting for the first turn to finish; native name still queued"
    } else {
        "no first-turn start observed within 1 s; native name still queued"
    }
}
fn accepted_at(item: &Value, file: &Path) -> Option<u64> {
    item["accepted_at"].as_u64().or_else(|| {
        let name = file.file_name()?.to_str()?;
        let nanos = name.split('-').next()?.parse::<u128>().ok()?;
        u64::try_from(nanos / 1_000_000_000).ok()
    })
}
/// Old queue files predate held_since; their nanosecond filename preserves the enqueue time.
pub(crate) fn held_since(state: &Path, name: &str, run: &str) -> Option<u64> {
    fs::read_dir(queue_dir(state, name))
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension()? != "json" {
                return None;
            }
            let item: Value = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
            if item["run"] != run
                || (!matches!(item["hold"].as_str(), Some("typing" | "cleanup"))
                    && item["hermes_wait"] != true)
            {
                return None;
            }
            item["held_since"].as_u64().or_else(|| {
                let file = entry.file_name();
                let nanos = file.to_str()?.split('-').next()?.parse::<u128>().ok()?;
                (nanos / 1_000_000_000).try_into().ok()
            })
        })
        .min()
}
pub(crate) fn held_cleanup(state: &Path, name: &str, run: &str) -> bool {
    fs::read_dir(queue_dir(state, name))
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|item| {
            let path = item.path();
            path.extension().is_some_and(|e| e == "json")
                && entry(&path).is_some_and(|v| v["run"] == run && v["hold"] == "cleanup")
        })
}
pub(crate) fn stalled(
    since: Option<u64>,
    last_input: Option<std::time::Duration>,
    at: std::time::Duration,
) -> bool {
    let limit = std::time::Duration::from_secs(120);
    since.is_some_and(|since| {
        at.checked_sub(std::time::Duration::from_secs(since))
            .is_some_and(|age| age > limit)
    }) && last_input.is_none_or(|last| at.checked_sub(last).is_some_and(|age| age > limit))
}
fn hold(item: &mut Value, reason: &str) {
    if reason == "hermes_ready" || item["hermes_wait"] == true {
        item["hermes_wait"] = json!(true);
        if item["held_since"].is_null() && item["hermes_wait_paused"] != true {
            item["held_since"] = item["accepted_at"]
                .as_u64()
                .map_or_else(|| json!(crate::now()), |at| json!(at));
        }
    } else if item["hold"] != reason {
        item["held_since"] = if matches!(reason, "typing" | "cleanup") {
            json!(crate::now())
        } else {
            Value::Null
        };
    }
    item["hold"] = json!(reason);
}

pub(crate) fn hermes_input_wait(process: &str, status: &str, composing: bool) -> bool {
    match (process, status, composing) {
        ("running", "working", _) | ("running", "idle", false) => false,
        ("running", _, _) => true,
        _ => false,
    }
}

fn hermes_clock_paused(view: &Value) -> bool {
    !hermes_input_wait(
        view["process"].as_str().unwrap_or("unknown"),
        view["status"].as_str().unwrap_or("unknown"),
        view["composing"] == true,
    )
}

fn hermes_wait_clock(item: &mut Value, paused: bool, now: u64) {
    if item["hermes_wait"] != true || (item["hermes_wait_paused"] == true) == paused {
        return;
    }
    if paused {
        let since = item["held_since"].as_u64().unwrap_or(now);
        item["hermes_wait_elapsed"] = json!(now.saturating_sub(since));
        item["held_since"] = Value::Null;
    } else {
        let elapsed = item["hermes_wait_elapsed"].as_u64().unwrap_or(0);
        item["held_since"] = json!(now.saturating_sub(elapsed));
    }
    item["hermes_wait_paused"] = json!(paused);
}

fn observe_hermes_wait(core: &Core, name: &str, run: &str, paused: bool) -> io::Result<bool> {
    let Some(_lock) = queue_lock(&core.state, name) else {
        return Ok(false);
    };
    let mut changed = false;
    let files = match fs::read_dir(queue_dir(&core.state, name)) {
        Ok(files) => files,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    for file in files.flatten() {
        let file = file.path();
        let Some(mut item) = entry(&file).filter(|v| v["run"] == run && v["hermes_wait"] == true)
        else {
            continue;
        };
        let old = item.clone();
        hermes_wait_clock(&mut item, paused, crate::now());
        if item != old {
            write_private(&file, &item.to_string())?;
            changed = true;
        }
    }
    Ok(changed)
}
fn mixed_file(state: &Path, name: &str) -> PathBuf {
    state
        .join("tell/mixed")
        .join(format!("{}.json", folder(name)))
}
fn entry(path: &Path) -> Option<Value> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}
pub fn mixed(state: &Path, name: &str, run: &str) -> bool {
    entry(&mixed_file(state, name)).is_some_and(|v| {
        v["run"] == run
            && v["startup"] != true
            && (v["state"] != "resolved" || v["resolution"] == "ownership_revoked")
    })
}
fn retain_startup_paste(
    core: &Core,
    name: &str,
    run: &str,
    text: &str,
    item: &Value,
) -> Result<()> {
    let mut record = entry(&typed_file(&core.state, name))
        .filter(|v| v["run"] == run && v["text"] == text && v["paste_ack"] == true)
        .context("startup paste ownership unavailable")?;
    record["state"] = json!("startup_pending");
    record["startup"] = json!(true);
    record["first_turn"] = json!(matches!(
        item["turn"].as_str(),
        Some("first" | "resumed_first")
    ));
    record["log_origin"] = item["log_origin"].clone();
    let file = mixed_file(&core.state, name);
    private_dir(file.parent().context("startup record folder missing")?)?;
    write_private(&file, &record.to_string())?;
    Ok(())
}
fn mark_mixed(
    state: &Path,
    name: &str,
    run: &str,
    text: &str,
    origin: Option<&crate::tell::LogOrigin>,
) -> io::Result<()> {
    let file = mixed_file(state, name);
    private_dir(file.parent().expect("mixed folder"))?;
    let mut record = json!({"run":run});
    if let Some(typed) = entry(&typed_file(state, name)).filter(|v| {
        v["run"] == run
            && v["text"] == text
            && v["delivery_id"].as_str().is_some_and(|s| !s.is_empty())
    }) {
        record = typed;
        record["state"] = json!("cleanup_only");
        record["origin"] = json!("not_sent");
        record["refused_at_ms"] = json!(unix_ms());
    }
    if let Some(origin) = origin {
        record["log_origin"] = json!(origin);
    }
    write_private(&file, &record.to_string())
}
pub(crate) fn pending_own(
    state: &Path,
    name: &str,
    run: &str,
    input: Option<std::time::Duration>,
) -> Option<Value> {
    let record = entry(&mixed_file(state, name))?;
    if record["run"] != run
        || !matches!(
            record["state"].as_str(),
            Some("unsent" | "cleanup_only" | "startup_pending")
        )
        || record["person_input"] != json!(input)
    {
        return None;
    }
    let typed = entry(&typed_file(state, name))?;
    if !record["delivery_id"]
        .as_str()
        .is_some_and(|s| !s.is_empty())
        || ["run", "delivery_id", "text", "person_input"]
            .iter()
            .any(|k| typed[*k] != record[*k])
    {
        return None;
    }
    record["text"].as_str().filter(|s| !s.is_empty())?;
    Some(record)
}
pub(crate) fn cleanup_record(state: &Path, name: &str, run: &str) -> Option<Value> {
    entry(&mixed_file(state, name)).filter(|v| v["run"] == run && v["state"] == "cleanup_only")
}
/// Numeric post-paste dialog evidence, bound to the acknowledged paste. No captured text.
pub(crate) fn note_rejected_dialog(
    state: &Path,
    name: &str,
    run: &str,
    revision: [u64; 5],
) -> io::Result<()> {
    for file in [typed_file(state, name), mixed_file(state, name)] {
        if let Some(mut record) = entry(&file).filter(|r| r["run"] == run && r["paste_ack"] == true)
        {
            record["dialog_revision"] = json!(revision);
            write_private(&file, &record.to_string())?;
        }
    }
    Ok(())
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CleanupOrigin {
    EnterIssued,
    NotSent,
    Unknown,
}
impl CleanupOrigin {
    fn value(self) -> Value {
        match self {
            Self::EnterIssued => json!("enter_issued"),
            Self::NotSent => json!("not_sent"),
            Self::Unknown => Value::Null,
        }
    }
    pub(crate) fn from_record(record: &Value) -> Self {
        match record["origin"].as_str() {
            Some("enter_issued") => Self::EnterIssued,
            Some("not_sent") => Self::NotSent,
            _ => Self::Unknown,
        }
    }
    pub(crate) fn permits_empty_composer(self) -> bool {
        self == Self::EnterIssued
    }
}
fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
/// A refused paste the box never showed can still paint late, while its bytes wait unread in the
/// pane's terminal or in a harness that has not drawn since. A fresh empty composer retires it
/// only when that input queue was empty before the screen was read, the harness has drawn since
/// the refusal (`generation`, the frame read, past `refused_generation`), and `settle` has passed.
/// An unreadable queue or generation keeps the hold; a lasting hold still raises the stall notice.
pub(crate) fn unpainted_paste_gone(
    record: &Value,
    unread: Option<usize>,
    generation: Option<u64>,
    settle: std::time::Duration,
) -> bool {
    record["state"] == "cleanup_only"
        && unread == Some(0)
        && generation
            .zip(record["refused_generation"].as_u64())
            .is_some_and(|(now, then)| now > then)
        && record["refused_at_ms"]
            .as_u64()
            .is_some_and(|at| u128::from(unix_ms().saturating_sub(at)) >= settle.as_millis())
}
/// Bind a new cleanup record to the pane frame current at its refusal.
fn note_refusal_frame(core: &Core, name: &str, run: &str) -> io::Result<()> {
    let Some(mut record) = cleanup_record(&core.state, name, run) else {
        return Ok(());
    };
    record["refused_generation"] = json!(core.output_generation(name, run));
    write_private(&mixed_file(&core.state, name), &record.to_string())
}
pub(crate) enum CleanupResolution {
    ClearedFailedDelivery,
    OwnershipRevoked,
    EmptyComposer,
}
pub(crate) fn finish_cleanup(
    state: &Path,
    name: &str,
    record: &Value,
    resolution: CleanupResolution,
) -> io::Result<()> {
    let file = mixed_file(state, name);
    if entry(&file).as_ref() == Some(record) {
        let mut resolved = record.clone();
        resolved["state"] = json!("resolved");
        resolved["resolution"] = json!(match resolution {
            CleanupResolution::ClearedFailedDelivery => "cleared_failed_delivery",
            CleanupResolution::OwnershipRevoked => "ownership_revoked",
            CleanupResolution::EmptyComposer => "empty_composer",
        });
        write_private(&file, &resolved.to_string())?;
    }
    Ok(())
}
pub(crate) fn cleanup_failed(
    core: &Core,
    name: &str,
    run: &str,
    text: &str,
    origin: CleanupOrigin,
) -> Result<()> {
    if retain_failed_cleanup(core, name, run, text, origin)? {
        core.resolve_own_delivery(name, run)?;
    }
    Ok(())
}
fn retain_failed_cleanup(
    core: &Core,
    name: &str,
    run: &str,
    text: &str,
    origin: CleanupOrigin,
) -> Result<bool> {
    let Some(mut record) = entry(&typed_file(&core.state, name)).filter(|v| {
        v["run"] == run
            && v["text"] == text
            && v["delivery_id"].as_str().is_some_and(|s| !s.is_empty())
    }) else {
        return Ok(false);
    };
    // Publish the non-submitting state atomically; an interrupted cleanup must never recover Enter.
    record["state"] = json!("cleanup_only");
    record["origin"] = origin.value();
    record["refused_at_ms"] = json!(unix_ms());
    record["refused_generation"] = json!(core.output_generation(name, run));
    let file = mixed_file(&core.state, name);
    private_dir(file.parent().expect("mixed folder"))?;
    write_private(&file, &record.to_string())?;
    Ok(true)
}
pub(crate) fn claim_own(state: &Path, name: &str, record: &Value) -> io::Result<bool> {
    let file = mixed_file(state, name);
    if !matches!(record["state"].as_str(), Some("unsent" | "startup_pending"))
        || entry(&file).as_ref() != Some(record)
    {
        return Ok(false);
    }
    let mut claimed = record.clone();
    claimed["state"] = json!("enter_attempted");
    claimed["attempted_at"] = json!(crate::now());
    write_private(&file, &claimed.to_string())?;
    // The rename itself must survive a crash before Enter can escape.
    fs::File::open(file.parent().expect("mixed folder"))?.sync_all()?;
    Ok(true)
}
pub(crate) fn finish_own(state: &Path, name: &str, record: &Value, sent: bool) -> io::Result<()> {
    let file = mixed_file(state, name);
    let mut current =
        entry(&file).ok_or_else(|| io::Error::other("own delivery record missing"))?;
    if current["delivery_id"] != record["delivery_id"] || current["state"] != "enter_attempted" {
        return Err(io::Error::other("own delivery record changed"));
    }
    current["resolution"] = json!(if sent {
        "resolved_own_delivery"
    } else {
        "own_delivery_outcome_unknown"
    });
    if sent {
        current["state"] = json!("resolved");
    }
    write_private(&file, &current.to_string())
}
fn clear_mixed(state: &Path, name: &str, run: &str) -> io::Result<()> {
    if mixed(state, name, run) {
        fs::remove_file(
            state
                .join("tell/mixed")
                .join(format!("{}.json", folder(name))),
        )?;
    }
    Ok(())
}
/// The recipient's delivery lock, if nobody holds it: delivery keeps it from taking a message out of
/// the queue until its outcome (and any cleanup record) is written; a refresh takes it too.
pub(crate) fn queue_lock(state: &Path, name: &str) -> Option<fs::File> {
    let dir = queue_dir(state, name);
    private_dir(&dir).ok()?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(dir.join(".lock"))
        .ok()?;
    lock.try_lock_exclusive().ok()?;
    Some(lock)
}
/// Lock before the registry, as delivery does; a rename must not orphan kept commands or tells.
pub(crate) fn rename_locks(state: &Path, old: &str, new: &str) -> Result<Vec<fs::File>> {
    let mut names = vec![old, new];
    names.sort_unstable();
    names.dedup();
    names
        .into_iter()
        .map(|name| {
            queue_lock(state, name).context("busy: input delivery in progress; retry rename")
        })
        .collect()
}
pub(crate) fn rename_files(state: &Path, old: &str, new: &str) -> Result<()> {
    if old == new {
        return Ok(());
    }
    for file in fs::read_dir(queue_dir(state, old))? {
        let path = file?.path();
        if path
            .extension()
            .is_some_and(|ext| ext == "json" || ext == "sending")
        {
            fs::rename(
                &path,
                queue_dir(state, new).join(path.file_name().context("missing queue filename")?),
            )?;
        }
    }
    for (from, to) in [
        (typed_file(state, old), typed_file(state, new)),
        (mixed_file(state, old), mixed_file(state, new)),
        (
            state
                .join("tell/delivery")
                .join(format!("{}.json", folder(old))),
            state
                .join("tell/delivery")
                .join(format!("{}.json", folder(new))),
        ),
    ] {
        match fs::rename(from, to) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            result => result?,
        }
    }
    Ok(())
}
fn clear_resolved_mix(
    core: &Core,
    name: &str,
    run: &str,
    held: Option<&fs::File>,
    observe_only: bool,
) -> Result<()> {
    let _lock = if held.is_none() {
        queue_lock(&core.state, name)
    } else {
        None
    };
    if held.is_none() && _lock.is_none() {
        return Ok(());
    }
    let r = core.registry()?;
    let a = core.by_name(&r, name)?;
    if !r.runs.iter().any(|r| r.agent_id == a.id && r.id == run) {
        return Ok(());
    }
    // Only a generation-bound, explicitly unsent record can authorize one recovery Enter.
    let resolved = if observe_only {
        core.observe_own_cleanup(name, run)?
    } else {
        core.resolve_own_delivery(name, run)?
    };
    if resolved.is_some() {
        return Ok(());
    }
    if cleanup_record(&core.state, name, run).is_some() {
        return Ok(());
    }
    // Re-read under the send lock: an earlier empty frame must not clear a newer mix.
    let raw = core.session_read_raw(name, None)?;
    if crate::composing::draft(crate::session::harness(&a.argv), &raw).as_deref() == Some("") {
        clear_mixed(&core.state, name, run)?;
    }
    Ok(())
}
// Only our own message is saved here, never captured human editor text. A person-input epoch
// invalidates ownership even when the person happens to type a prefix of the previous message.
fn typed_file(state: &Path, name: &str) -> PathBuf {
    state
        .join("tell")
        .join("typed")
        .join(format!("{}.json", folder(name)))
}
pub(crate) fn record_typed(
    state: &Path,
    name: &str,
    run: &str,
    text: &str,
    person_input: Option<std::time::Duration>,
    extended: bool,
) -> io::Result<String> {
    let file = typed_file(state, name);
    private_dir(file.parent().expect("typed folder"))?;
    let delivery = crate::id();
    let paste = format!("pctl-{delivery}");
    let lines = text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .matches('\n')
        .count();
    write_private(
        &file,
        &json!({"run":run,"text":text,"person_input":person_input,
        "delivery_id":delivery,"paste_id":paste,"extended":extended,
        "badge_lines":extended.then_some(lines),"paste_ack":false})
        .to_string(),
    )?;
    Ok(paste)
}
/// The native paste returned successfully while the caller still holds the registry lock.
pub(crate) fn acknowledge_paste(
    state: &Path,
    name: &str,
    run: &str,
    paste: &str,
    revision: u64,
    composer: Option<&str>,
) -> io::Result<()> {
    let file = typed_file(state, name);
    let Some(mut record) = entry(&file).filter(|r| r["run"] == run && r["paste_id"] == paste)
    else {
        return Err(io::Error::other(
            "paste ownership changed before acknowledgement",
        ));
    };
    record["hermes_composer"] = json!(composer);
    record["paste_ack"] = json!(true);
    record["paste_revision"] = json!(revision);
    write_private(&file, &record.to_string())
}
pub(crate) fn own_enter_revision(
    state: &Path,
    name: &str,
    run: &str,
    revision: u64,
) -> io::Result<()> {
    let file = typed_file(state, name);
    if let Some(mut record) = entry(&file).filter(|r| {
        r["run"] == run
            && r["paste_ack"] == true
            && r["paste_revision"]
                .as_u64()
                .is_some_and(|prior| prior.checked_add(1) == Some(revision))
    }) {
        record["paste_revision"] = json!(revision);
        write_private(&file, &record.to_string())?;
    }
    Ok(())
}
/// Bind the native badge only to our acknowledged paste, with no intervening input.
pub(crate) fn own_badge(
    state: &Path,
    name: &str,
    run: &str,
    text: &str,
    input: Option<std::time::Duration>,
    revision: u64,
    badge: &str,
) -> bool {
    let file = typed_file(state, name);
    let Some(mut record) = entry(&file)
        .filter(|r| r["run"] == run && r["text"] == text && r["person_input"] == json!(input))
    else {
        return false;
    };
    if record["extended"] != true {
        return true;
    }
    let Some((id, lines)) = crate::composing::claude_badge(badge) else {
        return false;
    };
    if record["paste_ack"] != true
        || record["paste_id"].as_str().is_none_or(str::is_empty)
        || record["paste_revision"] != revision
        || record["badge_lines"] != lines
    {
        return false;
    }
    if let Some(prior) = record["badge_id"].as_u64() {
        return prior == id;
    }
    record["badge_id"] = json!(id);
    write_private(&file, &record.to_string()).is_ok()
}
pub(crate) fn typed(
    state: &Path,
    name: &str,
    run: &str,
    person_input: Option<std::time::Duration>,
) -> Option<String> {
    let v: Value = serde_json::from_slice(&fs::read(typed_file(state, name)).ok()?).ok()?;
    (v["run"] == run && v["person_input"] == json!(person_input))
        .then(|| v["text"].as_str().map(str::to_owned))
        .flatten()
}
/// Authority is the exact composer observed during this acknowledged paste.
pub(crate) fn acknowledged_composer(
    state: &Path,
    name: &str,
    run: &str,
    text: &str,
    person_input: Option<std::time::Duration>,
    revision: u64,
) -> Option<String> {
    let record = entry(&typed_file(state, name))?;
    if record["run"] != run
        || record["text"] != text
        || record["person_input"] != json!(person_input)
        || record["paste_ack"] != true
        || record["paste_id"].as_str().is_none_or(str::is_empty)
        || record["paste_revision"] != revision
    {
        return None;
    }
    record["hermes_composer"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}
/// Keep the observed input high-water mark after a raw client leaves the pane.
/// This lock is separate because the observer may already hold the registry lock.
pub(crate) fn observe_hermes_input(
    state: &Path,
    name: &str,
    run: &str,
    observed: Option<std::time::Duration>,
) -> io::Result<Option<std::time::Duration>> {
    let dir = state.join("tell/person-input");
    let file = dir.join(format!("{}.json", folder(name)));
    if observed.is_none() && !file.exists() {
        return Ok(None);
    }
    private_dir(&dir)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(file.with_extension("lock"))?;
    fs2::FileExt::lock_exclusive(&lock)?;
    let record = match fs::read(&file) {
        Ok(bytes) => Some(serde_json::from_slice::<Value>(&bytes).map_err(io::Error::other)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let prior = record
        .as_ref()
        .filter(|v| v["run"] == run)
        .and_then(|v| v.get("input"))
        .map(|v| {
            serde_json::from_value::<Option<std::time::Duration>>(v.clone())
                .map_err(io::Error::other)
        })
        .transpose()?
        .flatten();
    let latest = prior.max(observed);
    if latest != prior {
        write_private(&file, &json!({"run":run,"input":latest}).to_string())?;
    }
    if entry(&typed_file(state, name))
        .is_some_and(|v| v["run"] == run && v["person_input"] != json!(latest))
    {
        revoke_composer(state, name, run)?;
    }
    Ok(latest)
}
pub(crate) fn revoke_composer(state: &Path, name: &str, run: &str) -> io::Result<()> {
    if entry(&typed_file(state, name)).is_some_and(|record| record["run"] == run) {
        forget_typed(state, name)?;
    }
    Ok(())
}

fn exact_cleanup_composer(record: &Value, actual: &str) -> bool {
    record["state"] == "cleanup_only"
        && CleanupOrigin::from_record(record) == CleanupOrigin::NotSent
        && record["paste_ack"] == true
        && record["hermes_composer"].as_str() == Some(actual)
        && !crate::composing::hermes_chip(actual)
        && record["text"]
            .as_str()
            .is_some_and(|text| crate::composing::exact_own(actual, text))
}

/// End live submission authority; only a known refusal may keep visible own bytes for cleanup.
pub(crate) fn retire_hermes_composer(state: &Path, name: &str, run: &str) -> io::Result<()> {
    let file = typed_file(state, name);
    let Some(mut typed) = entry(&file).filter(|v| v["run"] == run) else {
        return Ok(());
    };
    let cleanup = cleanup_record(state, name, run).filter(|record| {
        [
            "run",
            "text",
            "person_input",
            "delivery_id",
            "paste_id",
            "paste_revision",
        ]
        .iter()
        .all(|key| record[*key] == typed[*key])
            && record["hermes_composer"]
                .as_str()
                .is_some_and(|actual| exact_cleanup_composer(record, actual))
    });
    if cleanup.is_some() {
        typed["hermes_composer"] = Value::Null;
        write_private(&file, &typed.to_string())
    } else {
        revoke_composer(state, name, run)
    }
}

pub(crate) fn hermes_cleanup_owned(
    state: &Path,
    name: &str,
    run: &str,
    input: Option<std::time::Duration>,
    revision: u64,
    actual: &str,
) -> bool {
    let Some(record) = pending_own(state, name, run, input) else {
        return false;
    };
    if record["state"] != "cleanup_only" {
        return false;
    }
    let owned = record["paste_revision"] == revision && exact_cleanup_composer(&record, actual);
    if !owned {
        let _ = revoke_composer(state, name, run);
    }
    owned
}

pub(crate) fn forget_typed(state: &Path, name: &str) -> io::Result<()> {
    match fs::remove_file(typed_file(state, name)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
/// Every programmatic prompt takes the same durable FIFO path, even for an immediate send.
pub(crate) fn submit(
    core: &Core,
    name: &str,
    text: &str,
    view: &Value,
    first_turn: bool,
    resume_first: bool,
    origin: Option<&crate::tell::LogOrigin>,
) -> Result<Value> {
    submit_when(
        core,
        name,
        text,
        view,
        false,
        first_turn.then_some(if resume_first {
            "resumed_first"
        } else {
            "first"
        }),
        origin,
    )
}
/// Harness commands must not steer a running turn, even after a dialog or draft clears.
pub(crate) fn submit_idle(core: &Core, name: &str, text: &str, view: &Value) -> Result<Value> {
    submit_when(core, name, text, view, true, None, None)
}
fn submit_when(
    core: &Core,
    name: &str,
    text: &str,
    view: &Value,
    idle_only: bool,
    turn: Option<&str>,
    origin: Option<&crate::tell::LogOrigin>,
) -> Result<Value> {
    let run = view["run_id"].as_str().context("session has no run")?;
    let file = enqueue_with_origin(
        core,
        name,
        run,
        text,
        if view["harness"] == "hermes" && hermes_clock_paused(view) {
            "hermes_turn"
        } else if view["harness"] == "hermes" {
            "hermes_ready"
        } else if view["composing"] == true {
            "typing"
        } else {
            "ready"
        },
        (idle_only, turn),
        origin,
    )?;
    let outcome = drain(core, name, !idle_only, Some(&file), Some(view), None);
    let mut stalled = false;
    let mut not_sent_reason = None;
    let result = match outcome {
        Some(Ok(PromptSend::Sent)) => "delivered; acceptance unverified",
        Some(Ok(PromptSend::Mixed)) => "mixed_draft",
        Some(Ok(PromptSend::OutcomeUnknown)) => "outcome_unknown",
        Some(Ok(PromptSend::NotSent)) => "not_sent",
        Some(Ok(PromptSend::NotSentBecause(reason))) => {
            not_sent_reason = Some(reason);
            "not_sent"
        }
        Some(Err(e)) => return Err(e),
        _ => {
            let now = core.session_get(name)?;
            stalled = now["tell_stalled"] == true;
            if now["composing"] == true || view["composing"] == true {
                "queued_typing"
            } else if idle_only {
                "queued_idle"
            } else {
                "queued_blocked"
            }
        }
    };
    let mut v = json!({"name":name,"run_id":run,"status_before":view["status"],"result":result,
        "queue":len(&core.state,name)});
    if let Some(reason) = not_sent_reason {
        v["reason"] = json!(reason);
    }
    if turn == Some("resumed_first") && result.starts_with("queued") {
        v["reason"] = json!(if view["status"] == "blocked" {
            "waiting for a human decision"
        } else if result == "queued_typing" {
            "person input in progress"
        } else {
            "resumed session not ready"
        });
    }
    if view["harness"] == "hermes" && result.starts_with("queued") {
        v["held"] = json!(true);
        v["reason"] = json!("waiting for Hermes chat input; message kept, not sent");
    }
    if result.starts_with("queued")
        && (cleanup_record(&core.state, name, run).is_some()
            || held_cleanup(&core.state, name, run))
    {
        v["reason"] = json!("cleanup_pending");
    }
    if stalled && result.starts_with("queued") {
        v["stalled"] = json!(true);
    }
    Ok(v)
}

/// A send that failed in an unknown place may have left its paste in the composer: keep the run's
/// cleanup record (or, with no typed record to turn into one, a plain mixed record, which clears
/// once the composer is seen empty) so a refresh waits as it does for any refused paste.
fn keep_unknown_send(core: &Core, name: &str, run: &str, text: &str, item: &Value) -> Result<()> {
    let cleanup = retain_unknown_send(core, name, run, text, item)?;
    finish_unknown_send(core, name, run, text, item, cleanup)
}
/// A record that already reached a final state (delivered or dropped) must never be revived as an
/// unknown send. Only a revocation stays live, exactly as `mixed` treats it.
fn resolved_typed(state: &Path, name: &str, run: &str, text: &str) -> bool {
    let Some(typed) = entry(&typed_file(state, name)).filter(|v| {
        v["run"] == run
            && v["text"] == text
            && v["delivery_id"].as_str().is_some_and(|s| !s.is_empty())
    }) else {
        return false;
    };
    entry(&mixed_file(state, name)).is_some_and(|v| {
        v["state"] == "resolved"
            && v["resolution"] != "ownership_revoked"
            && v["delivery_id"] == typed["delivery_id"]
    })
}
fn retain_unknown_send(
    core: &Core,
    name: &str,
    run: &str,
    text: &str,
    item: &Value,
) -> Result<bool> {
    if resolved_typed(&core.state, name, run, text) {
        return Ok(false);
    }
    let cleanup = retain_failed_cleanup(core, name, run, text, CleanupOrigin::Unknown);
    if mixed(&core.state, name, run) {
        return Ok(cleanup.unwrap_or(false));
    }
    let cleanup = cleanup?;
    mark_mixed(
        &core.state,
        name,
        run,
        text,
        Some(&crate::tell::LogOrigin::from_entry(item)),
    )?;
    Ok(cleanup)
}
fn finish_unknown_send(
    core: &Core,
    name: &str,
    run: &str,
    text: &str,
    item: &Value,
    cleanup: bool,
) -> Result<()> {
    if !cleanup {
        return Ok(());
    }
    if resolved_typed(&core.state, name, run, text) {
        return Ok(());
    }
    let result = core.resolve_own_delivery(name, run);
    if mixed(&core.state, name, run) {
        return Ok(());
    }
    result?;
    mark_mixed(
        &core.state,
        name,
        run,
        text,
        Some(&crate::tell::LogOrigin::from_entry(item)),
    )?;
    Ok(())
}

/// The delivery error is the one the sender must see; a cleanup that also failed is only a note in
/// the tell log, never a replacement for it.
fn report_delivery_failure(
    core: &Core,
    name: &str,
    item: &Value,
    text: &str,
    error: anyhow::Error,
    cleanup: Result<()>,
) -> anyhow::Error {
    if let Err(cleanup) = cleanup {
        crate::tell::log_with_origin(
            core,
            "queue",
            name,
            &format!("cleanup_failed: {cleanup:#}"),
            text.len(),
            &crate::tell::LogOrigin::from_entry(item),
        );
    }
    error
}

/// Move a message out of the queue, with why.
fn drop_to(state: &Path, name: &str, file: &Path, reason: &str) -> Option<Value> {
    let mut item: Value = fs::read_to_string(file)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}));
    item["reason"] = json!(reason);
    let dir = dropped_dir(state, name);
    let base = file.file_stem().map(|s| s.to_string_lossy().into_owned());
    let to = dir.join(format!("{}.json", base.unwrap_or_default()));
    if private_dir(&dir).is_ok()
        && write_private(&to, &item.to_string()).is_ok()
        && fs::remove_file(file).is_ok()
    {
        if matches!(item["turn"].as_str(), Some("first" | "resumed_first"))
            && let Some(run) = item["run"].as_str()
        {
            let _ = change_turn(state, run, |turn| {
                turn["failed"] = json!(reason);
                turn["name_watch"] = json!(false);
            });
        }
        Some(item)
    } else {
        None
    }
}

pub(crate) fn is_notice(text: &str) -> bool {
    text.starts_with("[pctl] your message to ")
}
pub(crate) fn enqueue_notice(
    core: &Core,
    name: &str,
    text: &str,
    origin: Option<&crate::tell::LogOrigin>,
) -> Result<Value> {
    let r = core.registry()?;
    let agent = core.by_name(&r, name)?;
    let run = r
        .runs
        .iter()
        .find(|run| run.agent_id == agent.id)
        .context("sender stopped")?;
    let origin = origin
        .cloned()
        .unwrap_or_else(crate::tell::LogOrigin::from_caller);
    enqueue_with_origin(
        core,
        name,
        &run.id,
        text,
        "ready",
        (false, None),
        Some(&origin),
    )?;
    let mut response = json!({"name":name,"run_id":run.id,"result":"queued_blocked","queue":len(&core.state,name)});
    if !crate::tell::incoming_receipt().is_empty() {
        response["tell_origin"] = json!(origin);
    }
    Ok(response)
}
fn drop_message(core: &Core, name: &str, file: &Path, reason: &str, notify: bool) {
    if let Some(item) = drop_to(&core.state, name, file, reason) {
        crate::tell::log_with_origin(
            core,
            "queue",
            name,
            "dropped",
            item["text"].as_str().unwrap_or_default().len(),
            &crate::tell::LogOrigin::from_entry(&item),
        );
        if notify {
            if item["turn"] == "resumed_first" {
                notify_start_sender(core, name, reason);
            } else {
                notify_sender(
                    core,
                    name,
                    item["text"].as_str().unwrap_or_default(),
                    reason,
                    None,
                );
            }
        }
    }
}
fn notify_start_sender(core: &Core, name: &str, reason: &str) {
    let target = (|| {
        let registry = core.registry().ok()?;
        let starter = core.by_name(&registry, name).ok()?.started_by.clone()?;
        registry
            .agents
            .into_iter()
            .find(|a| a.id == starter && a.name != name)
            .map(|a| a.name)
    })();
    if let Some(target) = target {
        let text = format!(
            "[pctl] your message to {name} has an unknown delivery outcome: {reason}; check the recipient before resending."
        );
        let cfg = crate::tell::Config::load();
        let host = cfg.host.clone().unwrap_or_else(crate::bridge::hostname);
        let origin = crate::tell::LogOrigin::send(&host, &target, &cfg);
        let result = enqueue_notice(core, &target, &text, Some(&origin));
        let verdict = result
            .as_ref()
            .ok()
            .and_then(|v| v["result"].as_str())
            .unwrap_or("notice_unreachable");
        crate::tell::log_with_origin(core, "pctl", &target, verdict, 0, &origin);
    }
}
// The dropped record is committed before this one attempt. Notices have no sender line, so a
// failed notice cannot generate another notice, and it is never retried after a paste.
fn notify_sender(core: &Core, name: &str, text: &str, reason: &str, held_at: Option<u64>) {
    let mut destination = format!("notice-for:{name}");
    let cfg = crate::tell::Config::load();
    let local = cfg.host.clone().unwrap_or_else(crate::bridge::hostname);
    let mut origin = crate::tell::LogOrigin::unaddressed(&local);
    let result = (|| -> Result<Value> {
        let end = text.find(']').context("no session sender")?;
        let (sender, host) = crate::tell::parse_line(&text[..=end]).context("no session sender")?;
        destination = format!("{host}:{sender}");
        origin.address(&destination, &cfg);
        let body = text[end + 1..].trim_start();
        let excerpt: String = body
            .chars()
            .take(60)
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let uncertain =
            reason.contains("outcome unknown") || reason.contains("may or may not have arrived");
        let hermes = core.registry().is_ok_and(|r| {
            core.by_name(&r, name)
                .is_ok_and(|a| core.live_harness(a) == "hermes")
        });
        let advice = if hermes {
            "inspect unsubmitted text at the computer; clear or send it there; do not resend while text remains"
        } else if reason == RECIPIENT_UNRESPONSIVE {
            "kept in the queue at that time; inspect its receipt for current delivery status"
        } else if reason == "mixed into the person's draft" {
            "review the draft before resending"
        } else if uncertain {
            "check the recipient before resending"
        } else {
            "send it again"
        };
        let outcome = if reason == RECIPIENT_UNRESPONSIVE {
            format!(
                "was held at {}",
                crate::notes::stamp(held_at.unwrap_or_else(crate::now))
            )
        } else if uncertain {
            "has an unknown delivery outcome".into()
        } else {
            "was not delivered".into()
        };
        let notice =
            format!("[pctl] your message to {name} ({excerpt}…) {outcome}: {reason}; {advice}.");
        if host == local || host == crate::bridge::hostname() {
            return enqueue_notice(core, &sender, &notice, Some(&origin));
        }
        // Only saved, enabled computers are reachable states, never arbitrary sender-line hosts.
        let target = crate::machine::resolve(&host)?;
        let bin = std::env::var("PCTL_REMOTE_BIN").unwrap_or_else(|_| "pctl".into());
        let mut words = origin.environment().to_vec();
        words.extend([
            bin,
            "session".into(),
            "prompt".into(),
            sender.clone(),
            "-".into(),
        ]);
        let command = words
            .iter()
            .map(|word| crate::shell_quote(word))
            .collect::<Vec<_>>()
            .join(" ");
        let ssh = std::env::var("PCTL_SSH").unwrap_or_else(|_| "ssh".into());
        let output = core.command_output(
            crate::child_command(ssh).args([
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=2",
                "--",
                &target,
                &command,
            ]),
            Some(notice.as_bytes()),
        )?;
        anyhow::ensure!(output.status.success(), "notice destination unreachable");
        serde_json::from_slice(&output.stdout).context("invalid notice response")
    })();
    if let Ok(response) = &result
        && let Ok(peer) = serde_json::from_value(response["tell_origin"].clone())
    {
        origin.accept_receiver(&peer);
    }
    let verdict = result
        .as_ref()
        .ok()
        .and_then(|v| v["result"].as_str())
        .unwrap_or("notice_unreachable");
    crate::tell::log_with_origin(core, "pctl", &destination, verdict, 0, &origin);
}

/// Type the kept messages into the session if it can take them: idle (or, for a sender that is
/// about to type anyway, working). One caller delivers at a time; the others return at once.
pub fn deliver(core: &Core, name: &str, allow_working: bool) {
    let _ = drain(core, name, allow_working, None, None, None);
}
fn claim_error_file(state: &Path, name: &str, file: &Path) -> PathBuf {
    state
        .join("tell/recovery")
        .join(folder(name))
        .join(file.file_name().unwrap_or_default())
        .with_extension("json")
}
fn claim_error(
    state: &Path,
    name: &str,
    file: &Path,
    reason: &str,
    error: anyhow::Error,
) -> anyhow::Error {
    let record = claim_error_file(state, name, file);
    let saved = private_dir(record.parent().expect("claim recovery folder")).and_then(|_| {
        write_private(
            &record,
            &json!({"path":file,"reason":reason,"error":format!("{error:#}"),"at":crate::now()})
                .to_string(),
        )
    });
    let error = error.context(format!("{reason}: {}", file.display()));
    match saved {
        Ok(()) => error,
        Err(save) => error.context(format!(
            "claim recovery error could not be recorded: {save}"
        )),
    }
}
fn drain(
    core: &Core,
    name: &str,
    allow_working: bool,
    target: Option<&Path>,
    mut initial: Option<&Value>,
    held: Option<&fs::File>,
) -> Option<Result<PromptSend>> {
    let dir = queue_dir(&core.state, name);
    if len(&core.state, name) == 0 {
        return None;
    }
    let _lock = if held.is_none() {
        Some(queue_lock(&core.state, name)?)
    } else {
        None
    };
    let mut files: Vec<_> = fs::read_dir(&dir)
        .ok()?
        .filter_map(|f| f.ok().map(|f| f.path()))
        .collect();
    files.sort();
    for file in files
        .iter()
        .filter(|f| f.extension().is_some_and(|x| x == "sending"))
    {
        // Queue text is capped at 1 MiB when published; escaping can expand it sixfold.
        // Read our complete JSON here, just as on the ordinary queue path (also for old claims).
        let item = (|| -> Result<Value> {
            let item: Value = serde_json::from_str(&fs::read_to_string(file)?)?;
            Ok(item)
        })();
        let item = match item {
            Ok(item) => item,
            Err(error) => {
                return Some(Err(claim_error(
                    &core.state,
                    name,
                    file,
                    "unreadable interrupted claim",
                    error,
                )));
            }
        };
        let (Some(run), Some(text)) = (item["run"].as_str(), item["text"].as_str()) else {
            return Some(Err(claim_error(
                &core.state,
                name,
                file,
                "unreadable interrupted claim",
                anyhow::anyhow!("missing run or text"),
            )));
        };
        // The owned paste can carry an age annotation absent from the queued text.
        let delivered = entry(&typed_file(&core.state, name))
            .filter(|record| {
                record["run"] == run
                    && record["delivery_id"]
                        .as_str()
                        .is_some_and(|id| !id.is_empty())
            })
            .and_then(|record| record["text"].as_str().map(str::to_owned))
            .unwrap_or_else(|| text.to_owned());
        // The sender may have died after pasting but before publishing its cleanup record.
        // Keep the claim itself when its replacement hold cannot be published.
        if let Err(error) = keep_unknown_send(core, name, run, &delivered, &item) {
            return Some(Err(claim_error(
                &core.state,
                name,
                file,
                "interrupted delivery hold could not be saved",
                error,
            )));
        }
        drop_message(
            core,
            name,
            file,
            "interrupted while being typed in; it may or may not have arrived",
            true,
        );
        target?;
    }
    for file in files
        .iter()
        .filter(|f| f.extension().is_some_and(|x| x == "json"))
    {
        let item: Value = fs::read_to_string(file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(Value::Null);
        let (Some(run), Some(text)) = (item["run"].as_str(), item["text"].as_str()) else {
            drop_message(
                core,
                name,
                file,
                "unreadable",
                target != Some(file.as_path()),
            );
            if target == Some(file.as_path()) {
                return Some(Err(anyhow::anyhow!(
                    "not sent: queued message is unreadable or its recipient run changed; saved under tell/dropped"
                )));
            }
            target?;
            continue;
        };
        let expectation = crate::session::Expecting::enter(core, name, item.get("expected"));
        let _expected = match expectation {
            Ok(guard) => guard,
            Err(e) => {
                drop_message(
                    core,
                    name,
                    file,
                    &format!("invalid expected target: {e:#}"),
                    target != Some(file.as_path()),
                );
                if target == Some(file.as_path()) {
                    return Some(Err(e));
                }
                continue;
            }
        };
        if item.get("expected").is_some()
            && let Err(e) = core
                .registry()
                .and_then(|r| core.by_name(&r, name).map(|_| ()))
        {
            drop_message(
                core,
                name,
                file,
                &format!("expected target changed: {e:#}"),
                target != Some(file.as_path()),
            );
            if target == Some(file.as_path()) {
                return Some(Err(e));
            }
            continue;
        }
        // Only the just-enqueued first item can reuse its caller's view. The sender still takes
        // two fresh guarded editor/input samples before any paste; every later item is re-read.
        let view = match initial.take().filter(|_| target == Some(file.as_path())) {
            Some(view) => view.clone(),
            None => core.session_get(name).ok()?,
        };
        if view["run_id"].as_str() != Some(run) {
            drop_message(
                core,
                name,
                file,
                "the session was restarted while it waited (another run)",
                target != Some(file.as_path()),
            );
            if target == Some(file.as_path()) {
                return Some(Err(anyhow::anyhow!(
                    "not sent: queued message is unreadable or its recipient run changed; saved under tell/dropped"
                )));
            }
            target?;
            continue;
        }
        // A shell session whose agent has quit since this was queued: it is not typed into a shell.
        if view.get("foreground").is_some_and(Value::is_null) {
            drop_message(core, name, file, NO_AGENT, target != Some(file.as_path()));
            if target == Some(file.as_path()) {
                return Some(Err(anyhow::anyhow!(
                    "no_agent: {name} runs a shell; no agent to tell"
                )));
            }
            target?;
            continue;
        }
        let status = view["status"].as_str().unwrap_or("unknown");
        let paused = hermes_clock_paused(&view);
        let clocked = if view["harness"] == "hermes"
            && (item["hermes_wait"] != true
                || (!matches!(status, "idle" | "working") && item["hold"] != "hermes_ready")
                || (item["hermes_wait_paused"] == true) != paused)
        {
            let mut next = item.clone();
            if next["hermes_wait"] != true
                || (!matches!(status, "idle" | "working") && next["hold"] != "hermes_ready")
            {
                hold(&mut next, "hermes_ready");
            }
            hermes_wait_clock(&mut next, paused, crate::now());
            if next != item && write_private(file, &next.to_string()).is_err() {
                return None;
            }
            Some(next)
        } else {
            None
        };
        let item = clocked.as_ref().unwrap_or(&item);
        if item["paste_pending"] == true {
            let record = entry(&mixed_file(&core.state, name));
            let revoked = record.as_ref().is_some_and(|r| {
                r["state"] == "startup_pending"
                    && core
                        .startup_ownership_revoked(name, run, r)
                        .unwrap_or(false)
            });
            let outcome = match record.as_ref().and_then(|v| v["state"].as_str()) {
                Some("startup_pending") if !revoked => {
                    core.resolve_own_delivery(name, run).ok().flatten()
                }
                Some("resolved")
                    if record
                        .as_ref()
                        .is_some_and(|v| v["resolution"] == "resolved_own_delivery") =>
                {
                    Some(true)
                }
                Some("enter_attempted") => Some(false),
                _ => None,
            };
            let expired = item["retained_at"]
                .as_u64()
                .is_some_and(|at| crate::now().saturating_sub(at) >= STARTUP_PENDING_SECONDS)
                && status == "idle"
                && view["input_empty"] == true;
            if revoked || (expired && outcome.is_none()) {
                let reason = if revoked {
                    "delivery outcome unknown: input changed while the first task was pending; check the composer before resending"
                } else {
                    "delivery outcome unknown: the first paste did not appear before the deadline; check the composer before resending"
                };
                drop_message(core, name, file, reason, true);
                if file.exists() {
                    return None;
                }
                let _ = forget_typed(&core.state, name);
                if let Some(mut record) = record {
                    record["state"] = json!("resolved");
                    record["resolution"] = json!("startup_abandoned");
                    let _ = write_private(&mixed_file(&core.state, name), &record.to_string());
                }
                continue;
            }
            match outcome {
                Some(true) => {
                    if matches!(item["turn"].as_str(), Some("first" | "resumed_first")) {
                        let _ =
                            change_turn(&core.state, run, |turn| turn["delivered"] = json!(true));
                    }
                    let _ = fs::remove_file(file);
                    crate::tell::log_with_origin(
                        core,
                        "queue",
                        name,
                        "delivered",
                        text.len(),
                        &crate::tell::LogOrigin::from_entry(item),
                    );
                }
                Some(false) => {
                    drop_message(
                        core,
                        name,
                        file,
                        "delivery outcome unknown after Enter; never replay automatically",
                        target != Some(file.as_path()),
                    );
                }
                None => return None,
            }
            return None;
        }
        if cleanup_record(&core.state, name, run).is_some() {
            let _ = core.resolve_own_delivery(name, run);
            if cleanup_record(&core.state, name, run).is_some() {
                let mut held = item.clone();
                if held["hold"] != "cleanup" {
                    held["cleanup_resume_hold"] = held["hold"].clone();
                }
                hold(&mut held, "cleanup");
                let _ = write_private(file, &held.to_string());
                return None;
            }
        }
        if item["hold"] == "cleanup"
            && let Some(previous) = item.get("cleanup_resume_hold")
        {
            let mut restored = item.clone();
            restored["hold"] = previous.clone();
            restored.as_object_mut()?.remove("cleanup_resume_hold");
            let _ = write_private(file, &restored.to_string());
            return None;
        }
        let idle_only = item["idle_only"] == true;
        // An explicit rename can arrive before add has enqueued its automatic rename.
        let waits_for_turn = item["turn"] == "after"
            || (idle_only
                && turn_state(&core.state, run)
                    .is_some_and(|turn| turn["armed"] == true && turn["name_watch"] != false));
        // Refresh native work/idle evidence before applying stored turn expiry.
        let ready = !waits_for_turn || core.name_turn_ready(name, run).unwrap_or(false);
        let failed_first = item["turn"] == "after"
            && turn_state(&core.state, run).is_some_and(|turn| turn["failed"].is_string());
        if failed_first
            || idle_only
                && turn_state(&core.state, run)
                    .as_ref()
                    .and_then(turn_terminal)
                    .is_some()
        {
            drop_message(
                core,
                name,
                file,
                "first turn unresolved; native rename not submitted",
                target != Some(file.as_path()),
            );
            if target == Some(file.as_path()) {
                return Some(Ok(PromptSend::NotSent));
            }
            continue;
        }
        if waits_for_turn && !ready {
            // Native naming can wait for evidence without holding ordinary messages behind it.
            continue;
        }
        if view["composing"] == true && status != "blocked" && item["hold"] != "typing" {
            let mut held = item.clone();
            hold(&mut held, "typing");
            if write_private(file, &held.to_string()).is_err() {
                return None;
            }
        }
        // A message held for typing or a dialog would have been typed into the turn: once neither
        // is there, the harness's own queue takes it without waiting for the turn to end.
        if view["composing"] == true
            || (idle_only && status != "idle")
            || !(status == "idle"
                || (status == "working"
                    && (allow_working
                        || matches!(
                            item["hold"].as_str(),
                            Some("typing" | "blocked" | "cleanup")
                        ))))
        {
            return None;
        }
        let notice_guard = match crate::poh::tasks::notice_delivery(item) {
            Ok(guard) => guard,
            Err(error) => {
                let reason = crate::conversation::mask(&format!("{error:#}"))
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if item["task_notice_error"]["reason"] != reason {
                    let mut deferred = item.clone();
                    deferred["task_notice_error"] = json!({"reason":reason,"at":crate::now()});
                    if let Err(error) = write_private(file, &deferred.to_string()) {
                        return Some(Err(error.into()));
                    }
                    crate::tell::log_with_origin(
                        core,
                        "queue",
                        name,
                        &format!("deferred_task_notice: {reason}"),
                        text.len(),
                        &crate::tell::LogOrigin::from_entry(item),
                    );
                }
                continue;
            }
        };
        if let Some(reason) = notice_guard.drop_reason {
            drop_message(core, name, file, reason, false);
            if target == Some(file.as_path()) {
                return Some(Ok(PromptSend::NotSent));
            }
            continue;
        }
        let sending = file.with_extension("sending");
        if fs::rename(file, &sending).is_err() {
            return None;
        }
        let delivered_text = accepted_at(item, file).filter(|_| !idle_only).map_or_else(
            || text.to_string(),
            |sent| {
                crate::tell::aged_text(
                    text,
                    sent,
                    crate::now(),
                    crate::tell::Config::load().late_after_minutes.unwrap_or(10),
                )
            },
        );
        match core.session_prompt_send(
            name,
            run,
            &delivered_text,
            idle_only,
            matches!(item["turn"].as_str(), Some("first" | "resumed_first")),
            item["turn"] == "resumed_first",
        ) {
            Ok(PromptSend::AwaitingPaste) => {
                let result = (|| -> Result<()> {
                    retain_startup_paste(core, name, run, &delivered_text, item)?;
                    let mut pending = item.clone();
                    pending["paste_pending"] = json!(true);
                    pending["retained_at"] = json!(crate::now());
                    hold(&mut pending, "resumed session not ready");
                    write_private(&sending, &pending.to_string())?;
                    fs::rename(&sending, file)?;
                    Ok(())
                })();
                return match result {
                    Ok(()) => None,
                    Err(e) => Some(Err(e)),
                };
            }
            Ok(PromptSend::Held(reason)) => {
                // No paste occurred. Keep the same queue position, with the current hold reason.
                let mut held = item.clone();
                hold(&mut held, reason);
                let _ = write_private(&sending, &held.to_string());
                let _ = fs::rename(&sending, file);
                return None;
            }
            Ok(PromptSend::Sent) => {
                if matches!(item["turn"].as_str(), Some("first" | "resumed_first")) {
                    let _ = change_turn(&core.state, run, |turn| turn["delivered"] = json!(true));
                }
                let _ = clear_mixed(&core.state, name, run);
                let _ = fs::remove_file(&sending);
                crate::tell::log_with_origin(
                    core,
                    "queue",
                    name,
                    "delivered",
                    text.len(),
                    &crate::tell::LogOrigin::from_entry(item),
                );
                // A list/get observer must return within the bridge deadline, even with a backlog.
                if target.is_none() || target == Some(file.as_path()) {
                    return Some(Ok(PromptSend::Sent));
                }
            }
            Ok(PromptSend::OutcomeUnknown) => {
                // The record first: a delivery that dies after moving the message must leave the
                // cleanup record behind (a refresh waits for it), never only the dropped file.
                let cleanup = retain_failed_cleanup(
                    core,
                    name,
                    run,
                    &delivered_text,
                    CleanupOrigin::EnterIssued,
                )
                .unwrap_or(false);
                drop_message(
                    core,
                    name,
                    &sending,
                    "delivery outcome unknown after Enter; never replay automatically",
                    target != Some(file.as_path()),
                );
                crate::tell::log_with_origin(
                    core,
                    "queue",
                    name,
                    "outcome_unknown",
                    text.len(),
                    &crate::tell::LogOrigin::from_entry(item),
                );
                if cleanup {
                    let _ = core.resolve_own_delivery(name, run);
                }
                core.retire_hermes_paste(name, run);
                return if target == Some(file.as_path()) {
                    Some(Ok(PromptSend::OutcomeUnknown))
                } else {
                    None
                };
            }
            Ok(PromptSend::Mixed) => {
                // The record before the move to dropped/ (see OutcomeUnknown).
                let result = mark_mixed(
                    &core.state,
                    name,
                    run,
                    &delivered_text,
                    Some(&crate::tell::LogOrigin::from_entry(item)),
                )
                .and_then(|_| note_refusal_frame(core, name, run))
                .map(|_| PromptSend::Mixed)
                .map_err(Into::into);
                drop_message(
                    core,
                    name,
                    &sending,
                    if core.registry().is_ok_and(|r| {
                        core.by_name(&r, name)
                            .is_ok_and(|a| core.live_harness(a) == "hermes")
                    }) {
                        "left unsubmitted in Hermes"
                    } else {
                        "mixed into the person's draft"
                    },
                    target != Some(file.as_path()),
                );
                crate::tell::log_with_origin(
                    core,
                    "queue",
                    name,
                    "mixed_draft",
                    text.len(),
                    &crate::tell::LogOrigin::from_entry(item),
                );
                core.retire_hermes_paste(name, run);
                if target == Some(file.as_path()) {
                    return Some(result);
                }
                return None;
            }
            Ok(not_sent @ (PromptSend::NotSent | PromptSend::NotSentBecause(_))) => {
                let reason = match &not_sent {
                    PromptSend::NotSentBecause(reason) => {
                        format!("not sent: {reason}; no Enter sent")
                    }
                    _ => "not sent: composer did not settle or retain paste text; no Enter sent"
                        .into(),
                };
                // The record before the move to dropped/ (see OutcomeUnknown).
                let cleanup =
                    retain_failed_cleanup(core, name, run, &delivered_text, CleanupOrigin::NotSent)
                        .unwrap_or(false);
                drop_message(
                    core,
                    name,
                    &sending,
                    &reason,
                    target != Some(file.as_path()),
                );
                crate::tell::log_with_origin(
                    core,
                    "queue",
                    name,
                    "not_sent",
                    text.len(),
                    &crate::tell::LogOrigin::from_entry(item),
                );
                if cleanup {
                    let _ = core.resolve_own_delivery(name, run);
                }
                core.retire_hermes_paste(name, run);
                if target == Some(file.as_path()) {
                    return Some(Ok(not_sent));
                }
                return None;
            }
            Err(error) => {
                // The agent quit between the check and the typing: nothing reached the shell.
                let reason = if error.to_string().starts_with("no_agent") {
                    NO_AGENT
                } else {
                    // A paste or Enter may already have happened. Never automatically replay an uncertain send.
                    "delivery outcome unknown; do not replay automatically"
                };
                let cleanup = if reason != NO_AGENT {
                    match retain_unknown_send(core, name, run, &delivered_text, item) {
                        Ok(cleanup) => cleanup,
                        Err(hold) => {
                            return Some(Err(
                                hold.context("failed delivery hold could not be saved")
                            ));
                        }
                    }
                } else {
                    false
                };
                drop_message(core, name, &sending, reason, target != Some(file.as_path()));
                let error = report_delivery_failure(
                    core,
                    name,
                    item,
                    &delivered_text,
                    error,
                    finish_unknown_send(core, name, run, &delivered_text, item, cleanup),
                );
                core.retire_hermes_paste(name, run);
                if target == Some(file.as_path()) {
                    return Some(Err(error));
                }
                return None;
            }
        }
    }
    None
}

/// A hold that lasts is told once to the project's main, which can look at the box. A main's own
/// hold (or one in a project without a main) goes to `[tell] stall_notice`: a message to the main
/// would wait behind the same hold.
fn tell_main_stalled(core: &Core, name: &str, view: &Value) {
    let (Some(run), Some(since)) = (view["run_id"].as_str(), view["held_since"].as_u64()) else {
        return;
    };
    let main = (view["project_main"] != true)
        .then(|| {
            let r = core.registry().ok()?;
            let main = r
                .project_main(view["project_id"].as_str()?)
                .ok()
                .flatten()?;
            (main.name != name).then(|| main.name.clone())
        })
        .flatten();
    let cfg = crate::tell::Config::load();
    let to_main = main.is_some();
    let Some(to) = main.or(cfg.stall_notice.clone()) else {
        return;
    };
    // One mark per hold, made first and only once among readers: a failed message is logged,
    // never repeated on every read.
    let dir = core.state.join("tell/stalled").join(folder(name));
    if private_dir(&dir).is_err()
        || dir.join(format!("{run}-{since}.sent")).exists()
        || fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(format!("{run}-{since}")))
            .is_err()
    {
        return;
    }
    if to_main {
        let text = stall_text(name, view, since, None);
        let host = cfg.host.clone().unwrap_or_else(crate::bridge::hostname);
        let origin = crate::tell::LogOrigin::send(&host, &to, &cfg);
        let verdict = core
            .session_prompt_with_origin(&to, &text, &origin)
            .ok()
            .and_then(|v| v["result"].as_str().map(String::from))
            .unwrap_or_else(|| "not_sent".into());
        crate::tell::log_with_origin(core, "pctl", &to, &verdict, text.len(), &origin);
        return;
    }
    // Another computer or a front door can take a minute: sent by a pctl of its own, after the
    // read, which sends only a hold that is stalled when it looks.
    let child = std::env::current_exe().and_then(|exe| {
        crate::child_command(exe)
            .arg("--state")
            .arg(&core.state)
            .arg("--tmux")
            .arg(&core.tmux)
            .args(["stall-notice", "--", name])
            .env_remove("PCTL_AGENT_ID")
            .env_remove("PCTL_RUN_ID")
            .env_remove("PCTL_PROJECT_ID")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
    });
    if let Ok(mut child) = child {
        let _ = child.wait();
    }
}
/// `away` is this computer's name when the notice goes to another one, where the command alone
/// would read a session of that computer.
fn stall_text(name: &str, view: &Value, since: u64, away: Option<&str>) -> String {
    let minutes = crate::now().saturating_sub(since) / 60;
    let on = away.map(|h| format!(" on {h}")).unwrap_or_default();
    let quoted = crate::shell_quote(name);
    if view["tell_hold"] == "hermes_ready" {
        return format!(
            "[pctl] {quoted} has held {} message(s) for {minutes} min waiting for proven Hermes input; not sent. The messages are kept. See it{on}: pctl session read -- {quoted}",
            view["tell_queue"].as_u64().unwrap_or(0),
            quoted = crate::shell_quote(name),
        );
    }
    if view["tell_hold"] == "cleanup" {
        return format!(
            "[pctl] {quoted} has held {} message(s) for {minutes} min while cleanup of a prior refused paste remains unproven. The refused message will not be replayed. Check the input box{on}: pctl session read -- {quoted}",
            view["tell_queue"]
        );
    }
    format!(
        "[pctl] {quoted} has held {} message(s) for {minutes} min behind text in its input box that nobody has typed into since. It may be a person's unfinished draft: do not clear or submit it without the person. See it{on}: pctl session read -- {quoted}",
        view["tell_queue"]
    )
}
/// `pctl stall-notice NAME`: the read that found `name`'s hold stalled marked it; this sends it
/// once to `[tell] stall_notice`, as pctl, if it is stalled still. Nothing else can be sent.
pub fn stall_notice(core: &Core, name: &str) -> Result<Value> {
    let view = core.session_get(name)?;
    anyhow::ensure!(view["tell_stalled"] == true, "not_stalled: {name}");
    let (Some(run), Some(since)) = (view["run_id"].as_str(), view["held_since"].as_u64()) else {
        anyhow::bail!("not_stalled: {name}");
    };
    let cfg = crate::tell::Config::load();
    let to = cfg.stall_notice.clone().context("no [tell] stall_notice")?;
    let dir = core.state.join("tell/stalled").join(folder(name));
    anyhow::ensure!(
        dir.join(format!("{run}-{since}")).exists(),
        "not_marked: {name}"
    );
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join(format!("{run}-{since}.sent")))
        .context("already_sent")?;
    // A fixed folder: the held session's own folder name could carry a forged sender line.
    let host = cfg.host.clone().unwrap_or_else(crate::bridge::hostname);
    let away = match crate::tell::route(&to, &cfg, &host) {
        crate::tell::Route::Local(_) | crate::tell::Route::Codex(_) => None,
        _ => Some(host.as_str()),
    };
    let req = crate::tell::Request {
        text: stall_text(name, &view, since, away),
        to,
        wait: false,
        context: None,
        from_line: Some(crate::tell::sender_line("pctl", &host, "~")),
        herdr: None,
    };
    let origin = crate::tell::LogOrigin::send(&host, &req.to, &cfg);
    Ok(crate::tell::run_with_origin(core, &req, Some(origin)).json())
}

const DELIVERY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(125);
const STARTUP_PENDING_SECONDS: u64 = 120;

fn retained_startup(state: &Path, name: &str, run: &str) -> Option<Value> {
    fs::read_dir(queue_dir(state, name))
        .ok()?
        .flatten()
        .find_map(|f| {
            let value = entry(&f.path())?;
            (value["run"] == run && value["paste_pending"] == true).then_some(value)
        })
}

const DELIVERY_ATTEMPTS: u64 = 3;
const RECIPIENT_UNRESPONSIVE: &str = "recipient never accepted input";

fn retry_file(state: &Path, name: &str) -> PathBuf {
    state
        .join("tell/delivery")
        .join(format!("{}.json", folder(name)))
}

fn queue_head(state: &Path, name: &str) -> Option<PathBuf> {
    fs::read_dir(queue_dir(state, name))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "json" || e == "sending"))
        .min()
}

fn delivery_key(core: &Core, name: &str, run: &str, view: &Value) -> Result<Value> {
    let turn = turn_state(&core.state, run);
    Ok(
        json!({"run":run,"head":queue_head(&core.state,name).and_then(|p|p.file_name().map(|n|n.to_owned())),
        "screen":view["tell_screen_signature"],"status":view["status"],"empty":view["input_empty"],
        "composing":view["composing"],"person":view["recent_person_input"],
        "input_epoch":core.paste_epoch(view["agent_id"].as_str().context("missing recipient identity")?,run)?,
        "turn_terminal":turn.as_ref().and_then(turn_terminal),"turn":turn}),
    )
}

fn finish_delivery_attempt(core: &Core, name: &str, run: &str) -> Result<Option<(String, u64)>> {
    let retry = retry_file(&core.state, name);
    let Some(mut record) = entry(&retry).filter(|r| {
        r["attempts"]
            .as_u64()
            .is_some_and(|n| n >= DELIVERY_ATTEMPTS)
    }) else {
        return Ok(None);
    };
    let view = core.session_get(name)?;
    if record["key"] != delivery_key(core, name, run, &view)? {
        return Ok(None);
    }
    let Some(head) =
        queue_head(&core.state, name).filter(|p| p.extension().is_some_and(|e| e == "json"))
    else {
        return Ok(None);
    };
    let mut item = entry(&head).context("queued delivery unavailable")?;
    item["delivery_hold"] = json!({"reason":RECIPIENT_UNRESPONSIVE,"attempts":DELIVERY_ATTEMPTS});
    // The retry episode resets on redraw; this queue item's notice must not reset with it.
    let notified = item["delivery_notice_at"].as_u64().is_some();
    let held_at = crate::now();
    if !notified {
        item["delivery_notice_at"] = json!(held_at);
    }
    write_private(&head, &item.to_string())?;
    record["held"] = json!(true);
    write_private(&retry, &record.to_string())?;
    if notified {
        return Ok(None);
    }
    crate::tell::log_with_origin(
        core,
        "queue",
        name,
        "held_recipient_unresponsive",
        item["text"].as_str().unwrap_or_default().len(),
        &crate::tell::LogOrigin::from_entry(&item),
    );
    Ok(match item["text"].take() {
        Value::String(text) => Some((text, held_at)),
        _ => None,
    })
}

fn schedule_delivery(core: &Core, name: &str, run: &str, view: &Value) -> Result<()> {
    anyhow::ensure!(
        crate::build::own_executable_available(),
        "delivery helper binary differs from caller"
    );
    let Some(held) = queue_lock(&core.state, name) else {
        return Ok(());
    };
    let retry = retry_file(&core.state, name);
    let retained = retained_startup(&core.state, name, run);
    if view["tell_mixed"] == true || view["tell_stalled"] == true || retained.is_some() {
        use std::hash::{Hash, Hasher};
        let mut hash = std::hash::DefaultHasher::new();
        if let Ok(raw) = core.session_read_raw(name, None) {
            crate::composing::draft(view["harness"].as_str().unwrap_or_default(), &raw)
                .hash(&mut hash);
        }
        let key = json!({"run":run,"status":view["status"],"empty":view["input_empty"],
            "queue":view["tell_queue"],"mixed":view["tell_mixed"],"stalled":view["tell_stalled"],
            "hold":view["held_since"],"marker":entry(&mixed_file(&core.state,name)),
            "retained_at":retained.as_ref().map(|v| &v["retained_at"]),
            "input_revision":view["agent_id"].as_str().and_then(|id| core.paste_epoch(id, run).ok()),
            "composer_signature":hash.finish()});
        let prior = entry(&retry).filter(|r| r["key"] == key);
        if prior
            .as_ref()
            .is_some_and(|r| r["retry_after"].as_u64().unwrap_or(0) > crate::now())
        {
            return Ok(());
        }
        let delay = prior
            .and_then(|r| r["delay"].as_u64())
            .map_or(5, |d| (d * 2).min(30));
        private_dir(retry.parent().expect("delivery folder"))?;
        write_private(
            &retry,
            &json!({"key":key,"delay":delay,"retry_after":crate::now()+delay}).to_string(),
        )?;
    } else {
        let key = delivery_key(core, name, run, view)?;
        let prior = entry(&retry).filter(|r| r["key"] == key);
        anyhow::ensure!(
            prior.as_ref().is_none_or(|r| r["held"] != true),
            "held: {RECIPIENT_UNRESPONSIVE}; queued input resumes after the screen or input changes"
        );
        let now = crate::now();
        if prior.as_ref().is_some_and(|r| {
            r["attempted_at"].as_u64().is_some_and(|at| at <= now)
                && r["retry_after"].as_u64().is_some_and(|at| at > now)
        }) {
            return Ok(());
        }
        let attempts = prior
            .as_ref()
            .and_then(|r| r["attempts"].as_u64())
            .unwrap_or(0);
        // Three fresh guarded tries tolerate startup redraws; an unchanged pane then needs evidence.
        if attempts >= DELIVERY_ATTEMPTS {
            // A dead helper may not have published its hold. Finish and notify off the reader,
            // without making another input attempt or waiting for a remote sender here.
            let mut record = prior.context("missing delivery attempts")?;
            record["finish_only"] = json!(true);
            write_private(&retry, &record.to_string())?;
        } else {
            if prior.is_none()
                && let Some(head) = queue_head(&core.state, name)
                && let Some(mut item) = entry(&head)
                && item
                    .as_object_mut()
                    .is_some_and(|o| o.remove("delivery_hold").is_some())
            {
                write_private(&head, &item.to_string())?;
            }
            let delay = 2_u64.pow(attempts as u32 + 1).min(60);
            private_dir(retry.parent().expect("delivery folder"))?;
            write_private(
                &retry,
                &json!({"key":key,"attempts":attempts+1,"attempted_at":now,
                "retry_after":now.saturating_add(delay)})
                .to_string(),
            )?;
        }
    }
    let identity = serde_json::to_string(
        crate::build::own_executable().context("caller binary identity unavailable")?,
    )?;
    let fd = held.as_raw_fd();
    let mut command = crate::child_command(std::env::current_exe()?);
    command
        .arg("--state")
        .arg(&core.state)
        .arg("--tmux")
        .arg(&core.tmux)
        .args(["deliver-held", "--", name, run, &fd.to_string(), &identity])
        .env_remove("PCTL_AGENT_ID")
        .env_remove("PCTL_RUN_ID")
        .env_remove("PCTL_PROJECT_ID")
        .env_remove("PCTL_TELL_RECEIPT")
        .env_remove("PCTL_TELL_SENDER_HOST")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: setsid and fcntl are async-signal-safe; fd remains open through spawn.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() == -1 || libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    std::thread::spawn(move || child.wait());
    // Closing this copy retains the child's inherited flock until the worker exits.
    Ok(())
}

/// Internal child entry: one inherited recipient lock, one run, and a hard process-group deadline.
pub fn deliver_held(
    core: &Core,
    name: &str,
    run: &str,
    fd: i32,
    caller_binary: &str,
) -> Result<()> {
    // SAFETY: these calls only inspect this process and the supplied descriptor.
    anyhow::ensure!(
        fd > 2
            && unsafe { libc::fcntl(fd, libc::F_GETFD) } != -1
            && unsafe { libc::getpid() > 2 && libc::getpgrp() == libc::getpid() },
        "invalid delivery helper context"
    );
    anyhow::ensure!(
        crate::build::same_executable(caller_binary),
        "delivery helper binary differs from caller"
    );
    // SAFETY: the descriptor was checked above and ownership transfers exactly once here.
    let held = unsafe { fs::File::from_raw_fd(fd) };
    let (done, wait) = std::sync::mpsc::channel::<()>();
    // SAFETY: the validated helper leads its own process group, created by schedule_delivery.
    let group = unsafe { libc::getpgrp() };
    std::thread::spawn(move || {
        if matches!(
            wait.recv_timeout(DELIVERY_DEADLINE),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ) {
            // SAFETY: only this helper's isolated process group is terminated.
            unsafe {
                libc::kill(-group, libc::SIGKILL);
            }
        }
    });
    let expected = fs::metadata(queue_dir(&core.state, name).join(".lock"))?;
    let actual = held.metadata()?;
    anyhow::ensure!(
        actual.is_file() && actual.dev() == expected.dev() && actual.ino() == expected.ino(),
        "delivery lock identity changed"
    );
    held.try_lock_exclusive()?;
    // SAFETY: fd is held for this scope; prevent future exec children from inheriting the lock.
    anyhow::ensure!(
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != -1,
        "cannot seal delivery lock"
    );
    let result = (|| -> Result<Option<(String, u64)>> {
        let view = core.session_get(name)?;
        anyhow::ensure!(
            view["run_id"] == run,
            "stale_run: delivery recipient changed"
        );
        if view["tell_mixed"] == true {
            let _ = clear_resolved_mix(core, name, run, Some(&held), false);
        }
        if view["tell_stalled"] == true {
            tell_main_stalled(core, name, &view);
        }
        let finish_only = entry(&retry_file(&core.state, name))
            .is_some_and(|record| record["key"]["run"] == run && record["finish_only"] == true);
        if !finish_only && (view["status"] == "idle" || view["status"] == "working") {
            let _ = drain(core, name, false, None, None, Some(&held));
        }
        finish_delivery_attempt(core, name, run)
    })();
    drop(held);
    if let Ok(Some((text, held_at))) = &result {
        notify_sender(core, name, text, RECIPIENT_UNRESPONSIVE, Some(*held_at));
    }
    drop(done);
    result.map(|_| ())
}

fn mark_typing_hold(core: &Core, name: &str, run: &str) -> Result<()> {
    let Some(_lock) = queue_lock(&core.state, name) else {
        return Ok(());
    };
    for file in fs::read_dir(queue_dir(&core.state, name))?.flatten() {
        let file = file.path();
        if file.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let Some(mut item) = entry(&file)
            .filter(|v| v["run"] == run && v["hold"] != "typing" && v["paste_pending"] != true)
        else {
            continue;
        };
        let turn = turn_state(&core.state, run);
        let waits_for_turn = item["turn"] == "after"
            || (item["idle_only"] == true
                && turn
                    .as_ref()
                    .is_some_and(|t| t["armed"] == true && t["name_watch"] != false));
        if (waits_for_turn && !core.name_turn_ready(name, run).unwrap_or(false))
            || (item["turn"] == "after" && turn.as_ref().is_some_and(|t| t["failed"].is_string()))
            || (item["idle_only"] == true && turn.as_ref().and_then(turn_terminal).is_some())
        {
            continue;
        }
        hold(&mut item, "typing");
        write_private(&file, &item.to_string())?;
    }
    Ok(())
}

/// Readers schedule work without waiting for an editor, native receipt, or sender notice.
pub fn after_read(core: &Core, view: &mut Value) {
    let (Some(name), Some(run)) = (view["name"].as_str(), view["run_id"].as_str()) else {
        return;
    };
    let (name, run) = (name.to_owned(), run.to_owned());
    if view["harness"] == "hermes" && view["tell_queue"].as_u64().unwrap_or(0) > 0 {
        match observe_hermes_wait(core, &name, &run, hermes_clock_paused(view)) {
            Ok(true) => {
                if let Ok(fresh) = core.session_get(&name) {
                    for key in ["held_since", "tell_hold", "tell_stalled"] {
                        view[key] = fresh[key].clone();
                    }
                }
            }
            Ok(false) => {}
            Err(error) => view["tell_delivery_error"] = json!(error.to_string()),
        }
    }
    if view["composing"] == true
        && view["status"] != "blocked"
        && view["tell_queue"].as_u64().unwrap_or(0) > 0
        && let Err(error) = mark_typing_hold(core, &name, &run)
    {
        view["tell_delivery_error"] = json!(format!("{error:#}"));
    }
    if view["tell_mixed"] == true && view["input_empty"] == true {
        let _ = clear_resolved_mix(core, &name, &run, None, true);
        view["tell_mixed"] = json!(mixed(&core.state, &name, &run));
    }
    if (view["tell_mixed"] == true
        || view["tell_stalled"] == true
        || (view["tell_queue"].as_u64().unwrap_or(0) > 0
            && retained_startup(&core.state, &name, &run).is_some())
        || (view["tell_queue"].as_u64().unwrap_or(0) > 0
            && view["composing"] != true
            && matches!(view["status"].as_str(), Some("idle" | "working"))))
        && let Err(error) = schedule_delivery(core, &name, &run, view)
    {
        view["tell_delivery_error"] = json!(format!("{error:#}"));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn queue_refuses_more_than_one_mib_before_publication() {
        let state = tempfile::tempdir().unwrap();
        let text = "x".repeat(1024 * 1024);
        push_entry(state.path(), "w", "run1", &text, "ready", false, None).unwrap();
        let error = push_entry(
            state.path(),
            "w",
            "run1",
            &(text + "x"),
            "ready",
            false,
            None,
        )
        .expect_err("oversized messages must be refused before publication");
        assert!(error.to_string().contains("1048576 bytes"), "{error}");
        assert_eq!(len(state.path(), "w"), 1);
    }

    #[test]
    fn idle_watcher_keeps_authority_but_new_activity_stays_after_detach() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let before = Some(std::time::Duration::from_secs(100));
        assert_eq!(
            observe_hermes_input(state, "worker", "run", before).unwrap(),
            before
        );
        let paste = record_typed(state, "worker", "run", "payload", before, false).unwrap();
        acknowledge_paste(state, "worker", "run", &paste, 7, Some("[[ observed ]]")).unwrap();
        assert_eq!(
            observe_hermes_input(state, "worker", "run", before).unwrap(),
            before
        );
        assert!(acknowledged_composer(state, "worker", "run", "payload", before, 7).is_some());
        let after = Some(std::time::Duration::from_secs(101));
        assert_eq!(
            observe_hermes_input(state, "worker", "run", after).unwrap(),
            after
        );
        assert_eq!(
            observe_hermes_input(state, "worker", "run", None).unwrap(),
            after
        );
        assert_eq!(
            observe_hermes_input(state, "worker", "run", before).unwrap(),
            after
        );
        assert_eq!(
            acknowledged_composer(state, "worker", "run", "payload", before, 7),
            None
        );
        assert_eq!(
            observe_hermes_input(state, "worker", "new-run", None).unwrap(),
            None
        );
    }

    #[test]
    fn composer_authority_cannot_return_after_a_client_leaves() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let input = None;
        let paste = record_typed(state, "worker", "run", "payload", input, false).unwrap();
        assert_eq!(
            acknowledged_composer(state, "worker", "run", "payload", input, 7),
            None
        );
        acknowledge_paste(
            state,
            "worker",
            "run",
            &paste,
            7,
            Some("[[ observed native chip"),
        )
        .unwrap();
        assert_eq!(
            acknowledged_composer(state, "worker", "run", "payload", input, 7).as_deref(),
            Some("[[ observed native chip")
        );
        assert_eq!(
            acknowledged_composer(state, "worker", "run", "other", input, 7),
            None
        );
        assert_eq!(
            acknowledged_composer(state, "worker", "other", "payload", input, 7),
            None
        );
        assert_eq!(
            acknowledged_composer(
                state,
                "worker",
                "run",
                "payload",
                Some(std::time::Duration::from_secs(1)),
                7
            ),
            None
        );
        assert_eq!(
            acknowledged_composer(state, "worker", "run", "payload", input, 8),
            None
        );
        own_enter_revision(state, "worker", "run", 8).unwrap();
        assert!(acknowledged_composer(state, "worker", "run", "payload", input, 8).is_some());
        revoke_composer(state, "worker", "run").unwrap();
        assert_eq!(
            acknowledged_composer(state, "worker", "run", "payload", input, 8),
            None
        );
        assert!(
            acknowledge_paste(
                state,
                "worker",
                "run",
                &paste,
                8,
                Some("[[ a person's chip ]]"),
            )
            .is_err()
        );
        assert_eq!(
            acknowledged_composer(state, "worker", "run", "payload", input, 8),
            None
        );
    }

    #[test]
    fn folded_badge_binds_to_acknowledged_paste_and_unchanged_input() {
        use super::*;

        let temp = tempfile::tempdir().unwrap();
        let state = temp.path();
        let text = "a long first brief\nsecond line\nthird line";
        let paste = record_typed(state, "worker", "run", text, None, true).unwrap();
        assert!(!own_badge(
            state,
            "worker",
            "run",
            text,
            None,
            7,
            "[Pasted text #41 +2 lines]"
        ));
        acknowledge_paste(state, "worker", "run", &paste, 7, None).unwrap();
        assert!(!own_badge(
            state,
            "worker",
            "run",
            text,
            None,
            8,
            "[Pasted text #41 +2 lines]"
        ));
        assert!(!own_badge(
            state,
            "worker",
            "run",
            text,
            None,
            7,
            "[Pasted text #41 +3 lines]"
        ));
        assert!(own_badge(
            state,
            "worker",
            "run",
            text,
            None,
            7,
            "[Pasted text #41 +2 lines]"
        ));
        assert!(!own_badge(
            state,
            "worker",
            "run",
            text,
            None,
            7,
            "[Pasted text #42 +2 lines]"
        ));
        assert!(!own_badge(
            state,
            "worker",
            "run",
            text,
            Some(std::time::Duration::from_secs(1)),
            7,
            "[Pasted text #41 +2 lines]"
        ));
        own_enter_revision(state, "worker", "run", 8).unwrap();
        assert!(own_badge(
            state,
            "worker",
            "run",
            text,
            None,
            8,
            "[Pasted text #41 +2 lines]"
        ));
        own_enter_revision(state, "worker", "run", 10).unwrap();
        assert!(!own_badge(
            state,
            "worker",
            "run",
            text,
            None,
            10,
            "[Pasted text #41 +2 lines]"
        ));
        let short = record_typed(state, "worker", "run", "short", None, true).unwrap();
        acknowledge_paste(state, "worker", "run", &short, 11, None).unwrap();
        assert!(!own_badge(
            state,
            "worker",
            "run",
            "short",
            None,
            11,
            "[Pasted text #43 +13 lines]"
        ));
    }
    #[test]
    fn helper_deadline_covers_first_submission_phases_and_margin() {
        assert!(
            super::DELIVERY_DEADLINE >= std::time::Duration::from_secs(105),
            "helper must cover 30s paste + 30s starting + 30s receipt + 15s margin"
        );
    }
    #[test]
    fn enqueue_waiting_for_registry_refuses_the_replaced_run_before_publication() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let core = Core::new(temp.path().join("s"), "tmux".into()).unwrap();
        let project = core.register_project("demo", temp.path()).unwrap();
        let agent = core
            .register_agent(
                &project.id,
                "worker",
                temp.path(),
                vec!["claude".into()],
                "generic",
            )
            .unwrap();
        let mut registry = core.registry().unwrap();
        registry.agents[0].input_mode = "terminal-line".into();
        registry.runs.push(
            serde_json::from_value(json!({
                "id":"old", "agent_id":agent.id, "project_id":project.id,
                "server_instance":registry.server_instance, "session":"$0", "pane":"%0",
                "window":"@0", "pid":"1", "process_start":"birth", "started_at":1
            }))
            .unwrap(),
        );
        core.save(&registry).unwrap();
        let held = core.lock().unwrap();
        let worker = core.clone();
        let (send, done) = std::sync::mpsc::channel();
        let join = std::thread::spawn(move || {
            send.send(enqueue(
                &worker,
                "worker",
                "old",
                "must not retarget",
                "ready",
                false,
                None,
            ))
            .unwrap();
        });
        assert!(
            done.recv_timeout(std::time::Duration::from_millis(50))
                .is_err()
        );
        registry.runs[0].id = "replacement".into();
        core.save(&registry).unwrap();
        drop(held);
        let error = done
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
            .unwrap_err();
        join.join().unwrap();
        assert!(error.to_string().contains("stale_run"), "{error:#}");
        assert_eq!(len(&core.state, "worker"), 0);
        assert!(!core.state.join("refresh-observe.json").exists());
    }

    #[test]
    fn queued_browser_identity_survives_the_request_and_refuses_a_new_conversation() {
        use super::*;
        let temp = tempfile::tempdir().unwrap();
        let core = Core::new(temp.path().join("s"), "tmux".into()).unwrap();
        let project = core.register_project("demo", temp.path()).unwrap();
        let agent = core
            .register_agent(
                &project.id,
                "same",
                temp.path(),
                vec!["claude".into()],
                "generic",
            )
            .unwrap();
        let mut registry = core.registry().unwrap();
        registry.agents[0].set_conversation(Some("one".into()));
        core.save(&registry).unwrap();
        let expected = json!({"agent_id":agent.id,"harness":"claude","conversation":"one"});
        let file = {
            let _expected =
                crate::session::Expecting::enter(&core, "same", Some(&expected)).unwrap();
            push_entry(
                &core.state,
                "same",
                "run",
                "must not arrive",
                "blocked",
                false,
                None,
            )
            .unwrap()
        };
        let saved: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(saved["expected"]["agent_id"], agent.id);
        registry.agents[0].set_conversation(Some("two".into()));
        core.save(&registry).unwrap();
        let error = drain(&core, "same", true, Some(&file), None, None)
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("stale_session"));
        assert!(!file.exists());
        assert!(
            fs::read_dir(dropped_dir(&core.state, "same"))
                .unwrap()
                .flatten()
                .any(|entry| fs::read_to_string(entry.path())
                    .unwrap()
                    .contains("must not arrive"))
        );
    }

    #[test]
    fn a_stall_notice_quotes_the_name_and_says_the_computer_when_it_leaves() {
        let view = serde_json::json!({"tell_queue": 2});
        let here = super::stall_text("it's", &view, crate::now(), None);
        assert!(
            here.starts_with("[pctl] 'it'\\''s' has held 2")
                && here.ends_with("See it: pctl session read -- 'it'\\''s'"),
            "{here}"
        );
        let away = super::stall_text("w", &view, crate::now(), Some("host-a"));
        assert!(
            away.ends_with("See it on host-a: pctl session read -- 'w'"),
            "{away}"
        );
    }
    #[test]
    fn a_first_turn_requires_its_delivery_and_an_observed_or_native_end() {
        let d = tempfile::tempdir().unwrap();
        let state = d.path();
        prepare_turn(state, "screen").unwrap();
        observe_turn(state, "screen", "idle").unwrap();
        assert_ne!(turn_state(state, "screen").unwrap()["complete"], true);
        arm_turn(state, "screen", "our task", false).unwrap();
        observe_turn(state, "screen", "idle").unwrap();
        assert_ne!(turn_state(state, "screen").unwrap()["complete"], true);
        observe_turn(state, "screen", "working").unwrap();
        observe_turn(state, "screen", "idle").unwrap();
        assert_ne!(
            turn_state(state, "screen").unwrap()["complete"],
            true,
            "screen changes before delivery may still belong to startup"
        );
        change_turn(state, "screen", |t| t["delivered"] = json!(true)).unwrap();
        observe_turn(state, "screen", "working").unwrap();
        observe_turn(state, "screen", "idle").unwrap();
        assert_eq!(turn_state(state, "screen").unwrap()["complete"], true);

        prepare_turn(state, "hook").unwrap();
        arm_turn(state, "hook", "our task", false).unwrap();
        let stop = json!({"hook_event_name":"Stop"});
        turn_hook(state, "old-run", &stop, true).unwrap();
        turn_hook(state, "hook", &stop, true).unwrap();
        assert_ne!(turn_state(state, "hook").unwrap()["complete"], true);
        turn_hook(
            state,
            "hook",
            &json!({"hook_event_name":"UserPromptSubmit","prompt":"our task"}),
            false,
        )
        .unwrap();
        observe_turn(state, "hook", "idle").unwrap();
        assert_ne!(turn_state(state, "hook").unwrap()["complete"], true);
        std::thread::scope(|scope| {
            scope.spawn(|| change_turn(state, "hook", |t| t["delivered"] = json!(true)).unwrap());
            scope.spawn(|| turn_hook(state, "hook", &stop, true).unwrap());
        });
        let ready = turn_state(state, "hook").unwrap();
        assert_eq!(
            (ready["complete"].as_bool(), ready["delivered"].as_bool()),
            (Some(true), Some(true))
        );
        assert!(turn_state(state, "old-run").is_none());

        prepare_turn(state, "queued").unwrap();
        arm_turn(state, "queued", "our task", true).unwrap();
        change_turn(state, "queued", |t| t["delivered"] = json!(true)).unwrap();
        observe_turn(state, "queued", "working").unwrap();
        observe_turn(state, "queued", "idle").unwrap();
        assert_ne!(
            turn_state(state, "queued").unwrap()["complete"],
            true,
            "the prior turn ending is insufficient"
        );
        observe_turn(state, "queued", "working").unwrap();
        observe_turn(state, "queued", "idle").unwrap();
        assert_eq!(turn_state(state, "queued").unwrap()["complete"], true);
    }
    #[test]
    fn acceptance_survives_hold_changes_and_legacy_names() {
        let mut item = json!({"accepted_at":123,"hold":"ready"});
        hold(&mut item, "typing");
        hold(&mut item, "blocked");
        hold(&mut item, "typing");
        assert_eq!(accepted_at(&item, Path::new("invalid.json")), Some(123));
        assert_eq!(
            accepted_at(
                &json!({}),
                Path::new("000000000000000000000000000123000000000-a.json")
            ),
            Some(123)
        );
        assert_eq!(accepted_at(&json!({}), Path::new("invalid.json")), None);
    }

    use super::*;

    fn temp() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "pctl-tellq-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn typed_ownership_is_private_run_and_person_input_bound() {
        use std::{os::unix::fs::PermissionsExt, time::Duration};
        let st = temp();
        let input = Some(Duration::from_secs(123));
        record_typed(&st, "w", "r1", "our own message", input, false).unwrap();
        assert_eq!(
            typed(&st, "w", "r1", input).as_deref(),
            Some("our own message")
        );
        assert_eq!(typed(&st, "w", "r2", input), None);
        assert_eq!(typed(&st, "w", "r1", None), None);
        assert_eq!(typed(&st, "w", "r1", Some(Duration::from_secs(124))), None);
        assert_eq!(
            fs::metadata(typed_file(&st, "w"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        forget_typed(&st, "w").unwrap();
        assert_eq!(typed(&st, "w", "r1", input), None);
        forget_typed(&st, "w").unwrap();
        fs::remove_dir_all(st).unwrap();
    }
    #[test]
    fn held_age_and_person_quiet_must_both_exceed_two_minutes() {
        use std::time::Duration as D;
        assert!(!stalled(Some(10), None, D::from_secs(130)));
        assert!(stalled(Some(10), None, D::from_secs(131)));
        assert!(!stalled(
            Some(10),
            Some(D::from_secs(11)),
            D::from_secs(131)
        ));
        assert!(stalled(Some(10), Some(D::from_secs(11)), D::from_secs(132)));
        assert!(!stalled(None, None, D::MAX));
        assert!(!stalled(Some(u64::MAX), None, D::ZERO));
        assert!(!stalled(Some(0), Some(D::MAX), D::ZERO));
        assert!(stalled(Some(0), None, D::MAX));
    }
    #[test]
    fn hermes_wait_clock_excludes_working_time_and_preserves_prior_wait() {
        assert!(!hermes_input_wait("running", "working", false));
        assert!(!hermes_input_wait("running", "idle", false));
        assert!(!hermes_input_wait("exited", "exited", false));
        assert!(hermes_input_wait("running", "blocked", false));
        assert!(hermes_input_wait("running", "unknown", false));
        assert!(hermes_input_wait("running", "idle", true));
        let mut item = json!({"hermes_wait":true,"held_since":10,"hermes_wait_paused":false});
        hermes_wait_clock(&mut item, true, 20);
        assert!(item["held_since"].is_null());
        assert_eq!(item["hermes_wait_elapsed"], 10);
        hold(&mut item, "hermes_ready");
        assert!(
            item["held_since"].is_null(),
            "a hold reason must not restart a paused clock"
        );
        hermes_wait_clock(&mut item, false, 200);
        assert_eq!(item["held_since"], 190);
        hermes_wait_clock(&mut item, true, 210);
        hermes_wait_clock(&mut item, false, 600);
        assert_eq!(item["held_since"], 580);
        assert!(!stalled(
            item["held_since"].as_u64(),
            None,
            std::time::Duration::from_secs(700)
        ));
        assert!(stalled(
            item["held_since"].as_u64(),
            None,
            std::time::Duration::from_secs(701)
        ));
        let mut other = json!({"hold":"typing","held_since":10});
        hermes_wait_clock(&mut other, true, 20);
        assert_eq!(other, json!({"hold":"typing","held_since":10}));
    }

    #[test]
    fn hermes_ready_hold_has_a_bounded_age_and_a_truthful_notice() {
        let st = temp();
        let file = push_entry(
            &st,
            "held",
            "run1",
            "kept message",
            "hermes_ready",
            false,
            None,
        )
        .unwrap();
        assert!(held_since(&st, "held", "run1").is_some());
        let mut item: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        item["held_since"] = json!(10);
        for reason in ["ready", "typing", "blocked", "hermes_ready"] {
            hold(&mut item, reason);
            write_private(&file, &item.to_string()).unwrap();
            assert_eq!(held_since(&st, "held", "run1"), Some(10));
        }
        let notice = stall_text(
            "held",
            &json!({"tell_queue":1,"tell_hold":"hermes_ready"}),
            10,
            None,
        );
        assert!(
            notice.contains("Hermes") && notice.contains("not sent"),
            "{notice}"
        );
        assert!(!notice.contains("person's unfinished draft"), "{notice}");
    }
    #[test]
    fn held_timestamp_is_run_bound_and_reads_old_queue_filenames() {
        let st = temp();
        let file = push_entry(&st, "held", "run1", "message", "typing", false, None).unwrap();
        assert!(held_since(&st, "held", "run1").is_some());
        assert_eq!(held_since(&st, "held", "run2"), None);
        let mut item: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        item.as_object_mut().unwrap().remove("held_since");
        write_private(&file, &item.to_string()).unwrap();
        let legacy = file.with_file_name(format!("{:040}-legacy.json", 123_000_000_000_u128));
        fs::rename(file, &legacy).unwrap();
        assert_eq!(held_since(&st, "held", "run1"), Some(123));
        hold(&mut item, "typing");
        assert!(
            item["held_since"].is_null(),
            "legacy filename age must not reset"
        );
        hold(&mut item, "blocked");
        write_private(&legacy, &item.to_string()).unwrap();
        assert_eq!(held_since(&st, "held", "run1"), None);
        hold(&mut item, "typing");
        assert!(item["held_since"].as_u64().is_some());
        fs::remove_dir_all(st).unwrap();
    }

    #[test]
    fn names_become_safe_folders() {
        assert_eq!(folder("a-main_1"), "a-main_1");
        assert_eq!(folder("../x y"), "%2E%2E%2Fx%20y");
    }

    #[test]
    fn messages_are_kept_privately_and_in_order() {
        use std::os::unix::fs::PermissionsExt;
        let st = temp();
        assert_eq!(len(&st, "w"), 0);
        for i in 0..3 {
            push(&st, "w", "run1", &format!("m{i}")).unwrap();
        }
        assert_eq!(len(&st, "w"), 3);
        assert_eq!(len(&st, "other"), 0);
        let dir = queue_dir(&st, "w");
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let mut names: Vec<_> = fs::read_dir(&dir).unwrap().flatten().collect();
        names.sort_by_key(|e| e.file_name());
        let texts: Vec<String> = names
            .iter()
            .map(|e| {
                assert_eq!(e.metadata().unwrap().permissions().mode() & 0o777, 0o600);
                let v: Value =
                    serde_json::from_str(&fs::read_to_string(e.path()).unwrap()).unwrap();
                v["text"].as_str().unwrap().into()
            })
            .collect();
        assert_eq!(texts, ["m0", "m1", "m2"]);
        let first = names[0].path();
        let _ = drop_to(&st, "w", &first, "why");
        assert_eq!((len(&st, "w"), dropped(&st, "w")), (2, 1));
        fs::remove_dir_all(st).unwrap();
    }
    /// A real capture (PCTL 0.13.0): queue empty, two dropped tells; the refusal named neither.
    /// A dropped message is over: it is listed, and never holds a refresh.
    #[test]
    fn dropped_tells_are_listed_and_never_hold_a_refresh() {
        let st = temp();
        assert!(hold_line(&st, "w", Some("run1")).unwrap().is_none());
        assert!(holds(&st, "w", Some("run1"), 10, true).unwrap().is_empty());
        for (i, text) in ["old", "newer"].iter().enumerate() {
            let file = push_entry(&st, "w", "run1", text, "ready", false, None).unwrap();
            drop_to(&st, "w", &file, &format!("reason {i}")).unwrap();
        }
        assert_eq!((len(&st, "w"), dropped(&st, "w")), (0, 2));
        let seen = observation(&st, "w", Some("run1")).unwrap();
        assert_eq!(
            (&seen["pending"], &seen["unresolved"]),
            (&json!(0), &json!(false))
        );
        let items = holds(&st, "w", Some("run1"), 10, true).unwrap();
        assert_eq!(items.len(), 2);
        assert!(
            items
                .iter()
                .all(|i| i["kind"] == "dropped" && i["blocks_refresh"] == false)
        );
        assert!(
            items
                .iter()
                .all(|i| i["reason"].as_str().unwrap().starts_with("reason "))
        );
        assert!(
            items
                .iter()
                .all(|i| i["age_secs"].is_u64() && i["path"].is_string())
        );
        assert!(hold_line(&st, "w", Some("run1")).unwrap().is_none());
        // At most `limit` files are listed (and so opened), and none when dropped are left out.
        assert_eq!(holds(&st, "w", Some("run1"), 1, true).unwrap().len(), 1);
        assert!(holds(&st, "w", Some("run1"), 10, false).unwrap().is_empty());
        fs::remove_dir_all(st).unwrap();
    }
    #[test]
    fn a_waiting_message_a_claim_in_flight_and_a_stray_file_hold_and_are_named() {
        let st = temp();
        push(&st, "w", "run1", "m0").unwrap();
        let queue = queue_dir(&st, "w");
        fs::write(queue.join("odd.txt"), "x").unwrap();
        fs::write(queue.join("1.sending"), "{}").unwrap();
        let kinds: Vec<_> = holds(&st, "w", Some("run1"), 10, true)
            .unwrap()
            .iter()
            .map(|i| i["kind"].as_str().unwrap().to_string())
            .collect();
        for kind in ["queued", "sending", "stray"] {
            assert!(kinds.contains(&kind.to_string()), "{kinds:?}");
        }
        let seen = observation(&st, "w", Some("run1")).unwrap();
        assert_eq!(seen["unresolved"], true);
        let line = hold_line(&st, "w", Some("run1")).unwrap().unwrap();
        assert!(
            line.contains("1 queued") && line.contains("1 unreadable"),
            "{line}"
        );
        assert!(line.contains("in flight"), "{line}");
        fs::remove_dir_all(st).unwrap();
    }
    /// The mixed/cleanup record of the run holds a refresh (a refused paste may paint late); a
    /// resolved one, or another run's, does not.
    #[test]
    fn the_runs_mixed_record_holds_a_refresh_until_it_resolves() {
        let st = temp();
        mark_mixed(&st, "w", "run1", "text", None).unwrap();
        let seen = observation(&st, "w", Some("run1")).unwrap();
        assert_eq!(
            (&seen["pending"], &seen["unresolved"]),
            (&json!(0), &json!(true))
        );
        let line = hold_line(&st, "w", Some("run1")).unwrap().unwrap();
        assert!(line.contains("mixed/cleanup record"), "{line}");
        let items = holds(&st, "w", Some("run1"), 10, true).unwrap();
        assert!(
            items
                .iter()
                .any(|i| i["kind"] == "mixed" && i["blocks_refresh"] == true)
        );
        // Another run's record, or no run, holds nothing.
        assert_eq!(
            observation(&st, "w", Some("run2")).unwrap()["unresolved"],
            false
        );
        assert_eq!(observation(&st, "w", None).unwrap()["unresolved"], false);
        clear_mixed(&st, "w", "run1").unwrap();
        assert_eq!(
            observation(&st, "w", Some("run1")).unwrap()["unresolved"],
            false
        );
        assert!(hold_line(&st, "w", Some("run1")).unwrap().is_none());
        fs::remove_dir_all(st).unwrap();
    }
    /// F2: a pile of dropped files, or one huge one, is not read in full by a status poll.
    #[test]
    fn a_huge_or_a_big_pile_of_dropped_files_is_never_read_in_full() {
        let st = temp();
        let dir = dropped_dir(&st, "w");
        fs::create_dir_all(&dir).unwrap();
        for i in 0..2000 {
            fs::write(
                dir.join(format!("{i:05}.json")),
                format!("{{\"reason\":\"r{i}\"}}"),
            )
            .unwrap();
        }
        // A sparse 3 GiB file that sorts last: reading it whole would take gigabytes of memory.
        let huge = fs::File::create(dir.join("99999.json")).unwrap();
        huge.set_len(3 << 30).unwrap();
        let begun = std::time::Instant::now();
        let items = holds(&st, "w", Some("run1"), 10, true).unwrap();
        assert_eq!(items.len(), 10, "only `limit` dropped files are listed");
        assert!(items.iter().all(|i| i["reason"].is_string()));
        // Even listed, the huge one is read only up to the cap and is not one of ours (no reason).
        let all = holds(&st, "w", Some("run1"), usize::MAX, true).unwrap();
        let last = all.last().unwrap();
        assert_eq!(last["id"], "99999");
        assert!(last["reason"].is_null());
        assert!(
            begun.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            begun.elapsed()
        );
        // The refusal line never opens a dropped file.
        assert!(hold_line(&st, "w", Some("run1")).unwrap().is_none());
        fs::remove_dir_all(st).unwrap();
    }
    /// F3, F4: a sender or reason is anyone's text; the line is one clean, short line naming the
    /// session, not only the computer.
    #[test]
    fn the_refusal_line_is_clean_short_and_names_the_sending_session() {
        let st = temp();
        let dir = queue_dir(&st, "w");
        fs::create_dir_all(&dir).unwrap();
        let hostile = format!("evil\nFORGED\u{1b}[31m\r{}", "y".repeat(5000));
        fs::write(
            dir.join("1.json"),
            json!({"run":"run1","text":format!("[from {hostile} host-a /cwd · answer: msg x \"…\"] hi"),
                "accepted_at":crate::now(),"log_origin":{"sender_host":hostile,"receipt":hostile}})
            .to_string(),
        )
        .unwrap();
        fs::write(
            dir.join("2.json"),
            json!({"run":"run1","text":"[from sender host-b /w · answer: msg sender \"…\"] hi",
                "accepted_at":crate::now()-5,"log_origin":{"sender_host":"host-b"}})
            .to_string(),
        )
        .unwrap();
        let items = holds(&st, "w", Some("run1"), 10, true).unwrap();
        let sender = items[1]["sender"].as_str().unwrap();
        assert_eq!(sender, "sender@host-b");
        assert_eq!(items[1]["sender_session"], "sender");
        let line = hold_line(&st, "w", Some("run1")).unwrap().unwrap();
        assert!(!line.chars().any(char::is_control), "{line:?}");
        assert!(line.chars().count() < 400, "{}", line.chars().count());
        for item in &items {
            for key in ["sender", "receipt", "sender_session"] {
                if let Some(text) = item[key].as_str() {
                    assert!(
                        !text.chars().any(char::is_control) && text.chars().count() <= 140,
                        "{key}: {text:?}"
                    );
                }
            }
        }
        fs::remove_dir_all(st).unwrap();
    }
    /// F1: an error after the paste may have happened keeps a record that holds a refresh until
    /// the composer is seen empty.
    #[test]
    fn a_send_that_failed_in_an_unknown_place_keeps_a_mixed_record() {
        let temp = tempfile::tempdir().unwrap();
        let core = Core::new(temp.path().join("s"), "tmux".into()).unwrap();
        assert!(!mixed(&core.state, "w", "run1"));
        keep_unknown_send(&core, "w", "run1", "text", &json!({"text":"text"})).unwrap();
        assert!(mixed(&core.state, "w", "run1"));
        assert_eq!(
            observation(&core.state, "w", Some("run1")).unwrap()["unresolved"],
            true
        );
        assert_eq!(
            observation(&core.state, "w", Some("run2")).unwrap()["unresolved"],
            false
        );
    }
    /// Defect 1: a record already resolved (delivered or dropped) is never revived as an unknown
    /// send, on either write path; a genuinely new message in the same run still gets its hold.
    #[test]
    fn an_unknown_send_never_revives_a_resolved_record() {
        let temp = tempfile::tempdir().unwrap();
        let core = Core::new(temp.path().join("s"), "tmux".into()).unwrap();
        let item = json!({"text":"text"});
        record_typed(&core.state, "w", "run1", "text", None, false).unwrap();
        mark_mixed(&core.state, "w", "run1", "text", None).unwrap();
        let record = entry(&mixed_file(&core.state, "w")).unwrap();
        finish_cleanup(
            &core.state,
            "w",
            &record,
            CleanupResolution::ClearedFailedDelivery,
        )
        .unwrap();
        let resolved = entry(&mixed_file(&core.state, "w")).unwrap();
        assert_eq!(resolved["state"], "resolved");
        keep_unknown_send(&core, "w", "run1", "text", &item).unwrap();
        assert!(
            !mixed(&core.state, "w", "run1"),
            "a resolved record is not live"
        );
        assert_eq!(
            entry(&mixed_file(&core.state, "w")).unwrap(),
            resolved,
            "the resolved record is left alone"
        );
        finish_unknown_send(&core, "w", "run1", "text", &item, true).unwrap();
        assert_eq!(
            entry(&mixed_file(&core.state, "w")).unwrap(),
            resolved,
            "the second write path refuses too"
        );
        // A new message in the same run is not the resolved one and still gets its hold.
        record_typed(&core.state, "w", "run1", "next text", None, false).unwrap();
        keep_unknown_send(
            &core,
            "w",
            "run1",
            "next text",
            &json!({"text":"next text"}),
        )
        .unwrap();
        assert!(mixed(&core.state, "w", "run1"));
        assert_eq!(
            entry(&mixed_file(&core.state, "w")).unwrap()["state"],
            "cleanup_only"
        );
    }
    /// Defect 2: a cleanup that fails after a failed delivery must not replace the delivery error;
    /// it is only a note in the tell log.
    #[test]
    fn a_cleanup_error_never_hides_the_delivery_error() {
        let temp = tempfile::tempdir().unwrap();
        let core = Core::new(temp.path().join("s"), "tmux".into()).unwrap();
        let item = json!({"text":"hello","run":"run1"});
        let error = report_delivery_failure(
            &core,
            "w",
            &item,
            "hello",
            anyhow::anyhow!("the pane died while the paste was being typed"),
            Err(anyhow::anyhow!("cleanup record folder is read-only")),
        );
        assert_eq!(
            error.to_string(),
            "the pane died while the paste was being typed",
            "the delivery error is reported, not the cleanup error"
        );
        let log = fs::read_to_string(core.state.join("tell.log")).unwrap();
        assert!(
            log.contains("cleanup_failed: cleanup record folder is read-only"),
            "{log}"
        );
        let error = report_delivery_failure(
            &core,
            "w",
            &item,
            "hello",
            anyhow::anyhow!("the pane died while the paste was being typed"),
            Ok(()),
        );
        assert_eq!(
            error.to_string(),
            "the pane died while the paste was being typed"
        );
    }
    #[test]
    fn a_half_written_temp_in_the_queue_is_not_a_message_to_the_observer() {
        let st = temp();
        push(&st, "w", "run1", "m0").unwrap();
        let before = observation(&st, "w", None).unwrap();
        let queue = queue_dir(&st, "w");
        for temp in [
            "1.tmp".into(),
            crate::atomic::temp_of(&queue.join("1.json")),
        ] {
            fs::write(queue.join(temp.file_name().unwrap()), "{\"run\":").unwrap();
        }
        assert_eq!(observation(&st, "w", None).unwrap(), before);
        fs::remove_dir_all(st).unwrap();
    }
    #[test]
    fn clearing_a_mix_is_run_bound_and_preserves_dropped_messages() {
        let st = temp();
        let file = push_entry(
            &st,
            "worker",
            "run1",
            "synthetic message",
            "ready",
            false,
            None,
        )
        .unwrap();
        drop_to(&st, "worker", &file, "mixed into the person's draft").unwrap();
        mark_mixed(&st, "worker", "run1", "synthetic message", None).unwrap();
        clear_mixed(&st, "worker", "run2").unwrap();
        assert!(mixed(&st, "worker", "run1"));
        clear_mixed(&st, "worker", "run1").unwrap();
        assert!(!mixed(&st, "worker", "run1"));
        assert_eq!(dropped(&st, "worker"), 1);
        clear_mixed(&st, "worker", "run1").unwrap();
        fs::remove_dir_all(st).unwrap();
    }
    #[test]
    fn unpainted_paste_needs_read_bytes_a_new_frame_and_a_settle_window() {
        let settle = std::time::Duration::from_secs(5);
        let old = unix_ms() - 6_000;
        let record = |state: &str, at: Option<u64>, frame: Option<u64>| {
            json!({"run":"run","state":state,"origin":"not_sent","refused_at_ms":at,
                "refused_generation":frame})
        };
        // One table: (record, unread bytes on the pane tty, frame read now, retired).
        for (record, unread, frame, gone) in [
            (
                record("cleanup_only", Some(old), Some(7)),
                Some(0),
                Some(8),
                true,
            ),
            (
                record("cleanup_only", Some(old), Some(7)),
                Some(3),
                Some(8),
                false,
            ),
            (
                record("cleanup_only", Some(old), Some(7)),
                None,
                Some(8),
                false,
            ),
            (
                record("cleanup_only", Some(old), Some(7)),
                Some(0),
                Some(7),
                false,
            ),
            (
                record("cleanup_only", Some(old), Some(7)),
                Some(0),
                None,
                false,
            ),
            (
                record("cleanup_only", Some(old), None),
                Some(0),
                Some(8),
                false,
            ),
            (
                record("cleanup_only", Some(unix_ms()), Some(7)),
                Some(0),
                Some(8),
                false,
            ),
            (
                record("cleanup_only", None, Some(7)),
                Some(0),
                Some(8),
                false,
            ),
            (
                record("resolved", Some(old), Some(7)),
                Some(0),
                Some(8),
                false,
            ),
        ] {
            assert_eq!(
                unpainted_paste_gone(&record, unread, frame, settle),
                gone,
                "{record} {unread:?} {frame:?}"
            );
        }
    }
    #[test]
    fn cleanup_origin_requires_explicit_enter_evidence_for_empty_release() {
        for (origin, expected) in [
            (json!("enter_issued"), CleanupOrigin::EnterIssued),
            (json!("not_sent"), CleanupOrigin::NotSent),
            (Value::Null, CleanupOrigin::Unknown),
            (json!("unknown"), CleanupOrigin::Unknown),
            (json!("EnterIssued"), CleanupOrigin::Unknown),
            (json!(true), CleanupOrigin::Unknown),
        ] {
            let parsed = CleanupOrigin::from_record(&json!({"origin": origin}));
            assert_eq!(parsed, expected);
            assert_eq!(
                parsed.permits_empty_composer(),
                expected == CleanupOrigin::EnterIssued
            );
        }
        assert_eq!(
            CleanupOrigin::from_record(&json!({})),
            CleanupOrigin::Unknown
        );
    }
    #[test]
    fn hermes_refusal_keeps_cleanup_without_live_or_recovery_enter() {
        let st = temp();
        let input = Some(std::time::Duration::from_secs(100));
        let paste = record_typed(&st, "worker", "run", "visible own text", input, false).unwrap();
        acknowledge_paste(&st, "worker", "run", &paste, 7, Some("visible own text")).unwrap();
        let mut record = entry(&typed_file(&st, "worker")).unwrap();
        record["state"] = json!("cleanup_only");
        record["origin"] = CleanupOrigin::NotSent.value();
        private_dir(mixed_file(&st, "worker").parent().unwrap()).unwrap();
        write_private(&mixed_file(&st, "worker"), &record.to_string()).unwrap();
        retire_hermes_composer(&st, "worker", "run").unwrap();
        assert_eq!(
            acknowledged_composer(&st, "worker", "run", "visible own text", input, 7),
            None
        );
        assert!(!claim_own(&st, "worker", &record).unwrap());
        assert!(hermes_cleanup_owned(
            &st,
            "worker",
            "run",
            input,
            7,
            "visible own text"
        ));
        assert!(!hermes_cleanup_owned(
            &st,
            "worker",
            "run",
            input,
            7,
            "visible own text plus person"
        ));
        assert!(typed(&st, "worker", "run", input).is_none());
        fs::remove_dir_all(st).unwrap();
    }
    #[test]
    fn hermes_cleanup_refuses_chips_uncertain_sends_and_changed_input() {
        for (text, origin, changed) in [
            ("[[ hidden body ]]", CleanupOrigin::NotSent, false),
            ("visible own text", CleanupOrigin::EnterIssued, false),
            ("visible own text", CleanupOrigin::Unknown, false),
            ("visible own text", CleanupOrigin::NotSent, true),
        ] {
            let st = temp();
            let paste = record_typed(&st, "worker", "run", text, None, false).unwrap();
            acknowledge_paste(&st, "worker", "run", &paste, 7, Some(text)).unwrap();
            let mut record = entry(&typed_file(&st, "worker")).unwrap();
            record["state"] = json!("cleanup_only");
            record["origin"] = origin.value();
            private_dir(mixed_file(&st, "worker").parent().unwrap()).unwrap();
            write_private(&mixed_file(&st, "worker"), &record.to_string()).unwrap();
            retire_hermes_composer(&st, "worker", "run").unwrap();
            if changed {
                observe_hermes_input(
                    &st,
                    "worker",
                    "run",
                    Some(std::time::Duration::from_secs(101)),
                )
                .unwrap();
            }
            assert!(!hermes_cleanup_owned(&st, "worker", "run", None, 7, text));
            assert_eq!(
                acknowledged_composer(&st, "worker", "run", text, None, 7),
                None
            );
            assert!(!claim_own(&st, "worker", &record).unwrap());
            fs::remove_dir_all(st).unwrap();
        }
    }
    #[test]
    fn cleanup_only_witness_cannot_claim_a_recovery_enter() {
        let st = temp();
        record_typed(&st, "worker", "run", "owned", None, false).unwrap();
        mark_mixed(&st, "worker", "run", "owned", None).unwrap();
        let mut record = entry(&mixed_file(&st, "worker")).unwrap();
        assert_eq!(record["state"], "cleanup_only");
        assert_eq!(record["origin"], "not_sent");
        assert!(!claim_own(&st, "worker", &record).unwrap());
        for origin in [
            CleanupOrigin::EnterIssued,
            CleanupOrigin::NotSent,
            CleanupOrigin::Unknown,
        ] {
            record["state"] = json!("cleanup_only");
            record["origin"] = origin.value();
            write_private(&mixed_file(&st, "worker"), &record.to_string()).unwrap();
            assert!(pending_own(&st, "worker", "run", None).is_some());
            assert!(!claim_own(&st, "worker", &record).unwrap());
            assert_eq!(entry(&mixed_file(&st, "worker")).unwrap(), record);
        }
        fs::remove_dir_all(st).unwrap();
    }
    #[test]
    fn cleanup_receipts_distinguish_observation_from_revocation_and_erasure() {
        let st = temp();
        for (resolution, expected) in [
            (
                CleanupResolution::ClearedFailedDelivery,
                "cleared_failed_delivery",
            ),
            (CleanupResolution::OwnershipRevoked, "ownership_revoked"),
            (CleanupResolution::EmptyComposer, "empty_composer"),
        ] {
            let record = json!({"run":"run", "state":"cleanup_only", "delivery_id":expected});
            let file = mixed_file(&st, "worker");
            private_dir(file.parent().unwrap()).unwrap();
            write_private(&file, &record.to_string()).unwrap();
            finish_cleanup(&st, "worker", &record, resolution).unwrap();
            let resolved = entry(&file).unwrap();
            assert_eq!(resolved["state"], "resolved");
            assert_eq!(resolved["resolution"], expected);
            assert!(!claim_own(&st, "worker", &resolved).unwrap());
            finish_cleanup(&st, "worker", &record, CleanupResolution::OwnershipRevoked).unwrap();
            assert_eq!(entry(&file).unwrap(), resolved);
        }
        fs::remove_dir_all(st).unwrap();
    }
    #[test]
    fn recovery_witness_is_run_epoch_generation_bound_and_claimed_before_enter() {
        let st = temp();
        let pending = || {
            let mut record = entry(&typed_file(&st, "worker")).unwrap();
            record["state"] = json!("unsent");
            let file = mixed_file(&st, "worker");
            private_dir(file.parent().unwrap()).unwrap();
            write_private(&file, &record.to_string()).unwrap();
        };
        let input = Some(std::time::Duration::from_secs(1));
        record_typed(&st, "worker", "run1", "full own message", input, false).unwrap();
        pending();
        assert!(pending_own(&st, "worker", "run2", input).is_none());
        assert!(pending_own(&st, "worker", "run1", None).is_none());
        let first = pending_own(&st, "worker", "run1", input).unwrap();
        record_typed(&st, "worker", "run1", "full own message", input, false).unwrap();
        assert!(pending_own(&st, "worker", "run1", input).is_none());
        pending();
        assert!(!claim_own(&st, "worker", &first).unwrap());
        let record = pending_own(&st, "worker", "run1", input).unwrap();
        assert!(claim_own(&st, "worker", &record).unwrap());
        assert!(!claim_own(&st, "worker", &record).unwrap());
        assert!(pending_own(&st, "worker", "run1", input).is_none());
        finish_own(&st, "worker", &record, false).unwrap();
        assert!(mixed(&st, "worker", "run1"));
        assert!(pending_own(&st, "worker", "run1", input).is_none());
        finish_own(&st, "worker", &record, true).unwrap();
        assert!(!mixed(&st, "worker", "run1"));
        assert_eq!(
            entry(&mixed_file(&st, "worker")).unwrap()["resolution"],
            "resolved_own_delivery"
        );
        write_private(
            &mixed_file(&st, "worker"),
            &json!({"run":"run1"}).to_string(),
        )
        .unwrap();
        assert!(mixed(&st, "worker", "run1"));
        assert!(pending_own(&st, "worker", "run1", input).is_none());
        fs::remove_dir_all(st).unwrap();
    }
}
