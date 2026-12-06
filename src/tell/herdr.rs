//! Herdr namespace and guarded delivery, independent of the sender's runtime.
use super::{Outcome, Request, Verdict};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{
    io::{Read, Write},
    path::PathBuf,
    process::Stdio,
    time::{Duration, Instant},
};

/// Herdr routing for one `msg` command, read from that caller's environment at the command line.
/// Internal deliveries discover the target runtime without inheriting a sender identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HerdrRoute {
    pub session: String,
    /// msg runs inside a Herdr pane, so the sender is that pane's named agent.
    pub inside: bool,
}

impl HerdrRoute {
    pub fn from_env() -> Option<Self> {
        Self::from_vars(|key| std::env::var(key).ok().filter(|value| !value.is_empty()))
    }

    /// A PCTL session stays a PCTL sender even when HERDR_ENV leaks into it (a harness
    /// integration can export it); only a real Herdr pane, named by HERDR_PANE_ID, is inside.
    fn from_vars(var: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let inside = var("PCTL_AGENT_ID").is_none()
            && var("HERDR_ENV").as_deref() == Some("1")
            && var("HERDR_PANE_ID").is_some();
        let session = var("MSG_HERDR_SESSION")
            .or_else(|| inside.then(|| var("HERDR_SESSION").unwrap_or_else(|| "default".into())))?;
        Some(Self { session, inside })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_admission_preserves_unknown_in_the_receipt() {
        for status in ["idle", "done"] {
            let receipt = admitted(
                Outcome::new(Verdict::Reached, "proj-main"),
                send_state(Some(status)),
            )
            .json();
            assert_eq!(receipt["result"], "reached");
            assert!(receipt.get("status").is_none());
        }
        let receipt = admitted(
            Outcome::new(Verdict::Reached, "proj-main"),
            send_state(Some("unknown")),
        )
        .json();
        assert_eq!(receipt["result"], "typed_unconfirmed");
        assert_eq!(receipt["status"], "unknown");
        assert_eq!(send_state(Some("working")), SendState::Queue);
        assert_eq!(send_state(Some("blocked")), SendState::Refuse);
        assert_eq!(send_state(None), SendState::Refuse);
    }

    fn route(pairs: &[(&str, &str)]) -> Option<HerdrRoute> {
        HerdrRoute::from_vars(|key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
                .filter(|v| !v.is_empty())
        })
    }

    #[test]
    fn leaked_herdr_env_in_a_pctl_session_stays_on_pctl() {
        assert_eq!(route(&[("HERDR_ENV", "1"), ("PCTL_AGENT_ID", "a1")]), None);
        assert_eq!(route(&[("HERDR_ENV", "1")]), None);
        assert_eq!(
            route(&[
                ("HERDR_ENV", "1"),
                ("HERDR_PANE_ID", "w1:p1"),
                ("PCTL_AGENT_ID", "a1")
            ]),
            None
        );
    }

    #[test]
    fn a_real_herdr_pane_is_inside() {
        assert_eq!(
            route(&[
                ("HERDR_ENV", "1"),
                ("HERDR_PANE_ID", "w1:p1"),
                ("HERDR_SESSION", "s")
            ]),
            Some(HerdrRoute {
                session: "s".into(),
                inside: true
            })
        );
    }

    #[test]
    fn an_explicit_session_routes_from_outside() {
        assert_eq!(
            route(&[
                ("MSG_HERDR_SESSION", "default"),
                ("PCTL_AGENT_ID", "a1"),
                ("HERDR_ENV", "1")
            ]),
            Some(HerdrRoute {
                session: "default".into(),
                inside: false
            })
        );
    }
}

fn command(session: &str, args: &[&str], timeout: Duration) -> Result<String> {
    ensure!(
        !session.is_empty() && !session.starts_with('-'),
        "invalid Herdr session"
    );
    let mut command = crate::child_command("herdr");
    command.args(["--session", session]).args(args);
    command.env(
        "XDG_CONFIG_HOME",
        crate::poh::client::Client::for_session(session)?.cli_config_home()?,
    );
    if crate::poh::client::Client::from_env()
        .and_then(|c| c.session())
        .ok()
        .as_deref()
        != Some(session)
    {
        command
            .env_remove("HERDR_SOCKET_PATH")
            .env_remove("HERDR_CLIENT_SOCKET_PATH");
    }
    let (status, output) = bounded_output(command, timeout, false)?;
    ensure!(
        status.success(),
        "Herdr CLI failed ({status}); inspect the same target before retrying"
    );
    Ok(output)
}

pub(super) fn bounded_output(
    mut command: std::process::Command,
    timeout: Duration,
    kill_group: bool,
) -> Result<(std::process::ExitStatus, String)> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("start Herdr CLI")?;
    let (tx, rx) = std::sync::mpsc::channel();
    for pipe in [
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    ] {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let result = pipe.context("missing CLI output").and_then(|p| {
                p.take(1 << 20).read_to_end(&mut bytes)?;
                Ok(String::from_utf8_lossy(&bytes).into_owned())
            });
            let _ = tx.send(result);
        });
    }
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                if kill_group {
                    // SAFETY: the worker was spawned in its own process group; only that owned group is signalled.
                    unsafe {
                        libc::kill(-(child.id() as i32), libc::SIGKILL);
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
                bail!("Herdr timeout or process failure; do not replay");
            }
        }
    };
    let mut output = String::new();
    for _ in 0..2 {
        output.push_str(
            &rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .context("Herdr output timeout; do not replay")??,
        );
    }
    Ok((status, output))
}

fn json(session: &str, args: &[&str]) -> Result<Value> {
    serde_json::from_str(&command(session, args, Duration::from_secs(10))?)
        .context("invalid Herdr JSON")
}

#[derive(Debug, Eq)]
struct Occupant {
    terminal: String,
    pane: String,
    name: String,
    kind: String,
    native: Option<Value>,
    processes: Value,
    foreground_group: u64,
    admission: SendState,
}

impl PartialEq for Occupant {
    fn eq(&self, other: &Self) -> bool {
        // A status change between idle and unknown does not change the pane's occupant.
        (
            &self.terminal,
            &self.pane,
            &self.name,
            &self.kind,
            &self.native,
            &self.processes,
            self.foreground_group,
        ) == (
            &other.terminal,
            &other.pane,
            &other.name,
            &other.kind,
            &other.native,
            &other.processes,
            other.foreground_group,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SendState {
    Send,
    Unconfirmed,
    Queue,
    Refuse,
}
const SEND_STATES: &[(&str, SendState)] = &[
    ("idle", SendState::Send),
    ("done", SendState::Send),
    ("unknown", SendState::Unconfirmed),
    ("working", SendState::Queue),
    ("blocked", SendState::Refuse),
];
fn send_state(status: Option<&str>) -> SendState {
    SEND_STATES
        .iter()
        .find(|(name, _)| Some(*name) == status)
        .map_or(SendState::Refuse, |(_, state)| *state)
}
fn admitted(mut outcome: Outcome, admission: SendState) -> Outcome {
    if admission == SendState::Unconfirmed {
        outcome.status = Some("unknown".into());
        if outcome.result == Verdict::Reached {
            outcome.result = Verdict::TypedUnconfirmed;
        }
    }
    outcome
}

fn occupant(session: &str, target: &str) -> Result<Occupant> {
    let v = json(session, &["agent", "get", target])?;
    let a = &v["result"]["agent"];
    let field = |key| {
        a[key]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .with_context(|| format!("missing Herdr {key}"))
    };
    let admission = send_state(a["agent_status"].as_str());
    ensure!(
        matches!(admission, SendState::Send | SendState::Unconfirmed),
        "Herdr agent is working or blocked"
    );
    ensure!(
        a["launch_pending"] != true && a["interactive_ready"] != false,
        "Herdr agent is not ready"
    );
    let name = field("name")?;
    ensure!(
        name == target || a["pane_id"] == target,
        "Herdr name no longer owns target"
    );
    let kind = field("agent")?;
    ensure!(
        matches!(kind.as_str(), "claude" | "codex" | "opencode" | "hermes"),
        "unsupported Herdr composer"
    );
    let pane = field("pane_id")?;
    let p = json(session, &["pane", "process-info", "--pane", &pane])?;
    ensure!(
        p["result"]["process_info"]["shell_pid"]
            .as_u64()
            .is_some_and(|shell| shell > 0
                && Some(shell)
                    != p["result"]["process_info"]["foreground_process_group_id"].as_u64()),
        "Herdr foreground is the shell or cannot be proven to be an agent"
    );
    let processes = &p["result"]["process_info"]["foreground_processes"];
    ensure!(
        processes.as_array().is_some_and(|p| !p.is_empty()),
        "unknown foreground occupant"
    );
    Ok(Occupant {
        terminal: field("terminal_id")?,
        pane,
        name,
        kind,
        native: a.get("agent_session").cloned(),
        processes: processes.clone(),
        foreground_group: p["result"]["process_info"]["foreground_process_group_id"]
            .as_u64()
            .context("missing foreground process group")?,
        admission,
    })
}

fn screen(session: &str, o: &Occupant) -> Result<String> {
    command(
        session,
        &[
            "agent", "read", &o.pane, "--source", "visible", "--format", "ansi",
        ],
        Duration::from_secs(10),
    )
}

fn empty(session: &str, o: &Occupant) -> Result<()> {
    let raw = screen(session, o)?;
    ensure_empty_composer(&o.kind, &raw)
}

/// Shared send/close preflight. Unknown input is never treated as an empty editor.
pub fn ensure_empty_composer(kind: &str, raw: &str) -> Result<()> {
    ensure!(
        crate::composing::draft(kind, raw).as_deref() == Some(""),
        "Herdr composer is nonempty or cannot be proven empty"
    );
    let status = crate::session::screen_status(kind, raw, "");
    ensure!(status == "idle", "Herdr screen is not idle: {status}");
    Ok(())
}

fn same_after_enter(session: &str, o: &Occupant) -> Result<Value> {
    let v = json(session, &["agent", "get", &o.pane])?;
    let a = &v["result"]["agent"];
    ensure!(
        a["terminal_id"] == o.terminal
            && a["pane_id"] == o.pane
            && a["name"] == o.name
            && a["agent"] == o.kind,
        "Herdr occupant changed after Enter"
    );
    if let Some(native) = &o.native {
        ensure!(
            a.get("agent_session") == Some(native),
            "Herdr native session changed after Enter"
        );
    }
    let p = json(session, &["pane", "process-info", "--pane", &o.pane])?;
    ensure!(
        p["result"]["process_info"]["foreground_process_group_id"].as_u64()
            == Some(o.foreground_group),
        "Herdr foreground changed after Enter"
    );
    Ok(a.clone())
}

pub(super) fn namespace(route: Option<&HerdrRoute>) -> Result<(String, Vec<Value>)> {
    let client = match route {
        Some(route) => crate::poh::client::Client::for_session(&route.session)?,
        None => crate::poh::client::Client::from_env()?,
    };
    Ok((
        client.session()?,
        client.live_agents_with_timeout(Duration::from_secs(2))?,
    ))
}

pub(super) fn caller() -> Result<Option<String>> {
    crate::poh::client::Client::available_caller()
}

fn queue_dir() -> Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let path = crate::poh::roster::path()?
        .parent()
        .context("Herdr queue parent")?
        .join("messages");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&path)?;
    Ok(path)
}

fn queue_key(session: &str, name: &str) -> String {
    use sha2::{Digest, Sha256};
    format!(
        "{:x}",
        Sha256::digest(format!("{session}:{name}").as_bytes())
    )
}

fn queue_lock(key: &str) -> Result<Option<std::fs::File>> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(queue_dir()?.join(format!("{key}.lock")))?;
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(file)),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn binding(agent: &Value) -> Value {
    serde_json::json!({"name":agent["name"],"pane_id":agent["pane_id"],"terminal_id":agent["terminal_id"],"agent":agent["agent"],"agent_session":agent["agent_session"]})
}

#[derive(serde::Deserialize)]
struct Queued {
    session: String,
    to: String,
    name: String,
    line: String,
    text: String,
    binding: Value,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    notice: bool,
    #[serde(default)]
    task_binding: Option<Value>,
    /// Held for a resting session: the native conversation its roster entry held. Released only
    /// to a harness that reports this same conversation.
    #[serde(default)]
    conversation: Option<String>,
}

fn queue_record(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let staging = path.with_extension(format!("record-{}", uuid::Uuid::new_v4()));
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&staging)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(staging, path)?;
    Ok(())
}

fn undelivered(path: &std::path::Path, item: &Queued, reason: &str) -> Result<()> {
    std::fs::rename(path, path.with_extension("undelivered"))?;
    std::fs::write(
        path.with_extension("undelivered-record"),
        serde_json::to_vec(
            &serde_json::json!({"reason":reason,"name":item.name,"project":item.project}),
        )?,
    )?;
    notify_undelivered(path, item, reason)
}

fn notify_undelivered(path: &std::path::Path, item: &Queued, reason: &str) -> Result<()> {
    if item.notice {
        return Ok(());
    }
    use std::os::unix::fs::OpenOptionsExt;
    let notice = path.with_extension("notice");
    let sender = item
        .line
        .find(']')
        .and_then(|end| super::parse_line(&item.line[..=end]))
        .map(|(sender, _)| sender);
    if sender
        .as_deref()
        .is_some_and(|sender| sender.starts_with("job:"))
    {
        if std::fs::read(&notice)
            .ok()
            .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
            .is_some_and(|v| v["result"] == "notice_reopened")
        {
            return Ok(());
        }
        if crate::poh::tasks::reopen_job_notice(&item.text, &item.to)? {
            let mut record = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&notice)?;
            record.write_all(b"{\"result\":\"notice_reopened\"}\n")?;
            record.sync_all()?;
        }
        return Ok(());
    }
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&notice)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    file.write_all(b"notification attempt in progress\n")?;
    file.sync_all()?;
    let receipt = (|| -> Result<Value> {
        let end = item.line.find(']').context("queued message has no sender line")?;
        let (sender, host) = super::parse_line(&item.line[..=end]).context("queued message has no session sender")?;
        let text = format!("[pctl] your message to {} was not delivered: {reason}; kept as undelivered; inspect the recipient before resending.", item.name);
        crate::poh::tasks::legacy_job(&["msg", &format!("{host}:{sender}"), &text], Some(("pctl", &std::env::current_dir()?)))
    })().unwrap_or_else(|e| serde_json::json!({"result":"notice_unreachable","error":format!("{e:#}")}));
    file.set_len(0)?;
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&serde_json::to_vec(&receipt)?)?;
    file.sync_all()?;
    Ok(())
}

fn pending(key: &str) -> Result<Vec<PathBuf>> {
    let mut files = std::fs::read_dir(queue_dir()?)?
        .filter_map(|p| p.ok().map(|p| p.path()))
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(key))
                && p.extension().is_some_and(|e| e == "json")
        })
        .collect::<Vec<_>>();
    files.sort();
    Ok(files)
}

fn payload(line: &str, req: &Request) -> Result<String> {
    let text = format!("{line}\n{}", req.text);
    ensure!(
        !text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t')),
        "message contains terminal control characters"
    );
    Ok(text)
}

/// The project of an open Herdr roster session named `name`; with no live agent of that name
/// it is resting.
pub(super) fn resting(name: &str) -> Option<String> {
    let roster = crate::poh::roster::Log::new(crate::poh::roster::path().ok()?)
        .read()
        .ok()?;
    let entry = roster.entries.get(name)?;
    entry.closed.is_none().then(|| entry.project.clone())
}

/// The server name the queue keys on, without reaching the server.
pub(super) fn offline_session(route: Option<&HerdrRoute>) -> Option<String> {
    match route {
        Some(route) => crate::poh::client::Client::for_session(&route.session),
        None => crate::poh::client::Client::from_env(),
    }
    .and_then(|client| client.session())
    .ok()
}

/// Keeps a message for a resting session; `flush` delivers it once the session is live again.
pub(super) fn hold(
    session: &str,
    to: &str,
    name: &str,
    line: &str,
    req: &Request,
    project: &str,
) -> Outcome {
    if let Err(e) = payload(line, req) {
        return Outcome::because(Verdict::Refused, to, format!("{e:#}"));
    }
    let key = queue_key(session, name);
    let admission = (|| -> Result<()> {
        let _lock =
            queue_lock(&key)?.context("Herdr recipient is delivering a message; retry later")?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let path = queue_dir()?.join(format!("{key}-{stamp:032}-{}.json", uuid::Uuid::new_v4()));
        let conversation = crate::poh::roster::Log::new(crate::poh::roster::path()?)
            .read()?
            .entries
            .get(name)
            .and_then(|entry| entry.conversation.clone());
        let mut item = serde_json::json!({"session":session,"to":to,"name":name,"line":line,"text":req.text,"binding":null,"project":project,"notice":req.text.starts_with("[pctl] your message"),"conversation":conversation});
        crate::poh::tasks::bind_notice(&mut item)?;
        queue_record(&path, &serde_json::to_vec(&item)?)?;
        std::fs::File::open(path.parent().context("queue parent")?)?.sync_all()?;
        Ok(())
    })();
    match admission {
        Ok(()) => Outcome::because(
            Verdict::Held,
            to,
            "the session is resting; kept and delivered after it is restored",
        ),
        Err(e) => Outcome::because(Verdict::Refused, to, format!("{e:#}")),
    }
}

pub(super) fn deliver(session: &str, to: &str, name: &str, line: &str, req: &Request) -> Outcome {
    if let Err(e) = payload(line, req) {
        return Outcome::because(Verdict::Refused, to, format!("{e:#}"));
    }
    let key = queue_key(session, name);
    let admission = (|| -> Result<bool> {
        let _lock =
            queue_lock(&key)?.context("Herdr recipient is delivering a message; retry later")?;
        let agent = crate::poh::client::Client::for_session(session)?
            .rpc("agent.get", serde_json::json!({"target":name}))?["agent"]
            .clone();
        let state = send_state(agent["agent_status"].as_str());
        ensure!(
            state != SendState::Refuse,
            "Herdr agent is blocked or unavailable"
        );
        if state != SendState::Queue && pending(&key)?.is_empty() {
            return Ok(false);
        }
        anyhow::ensure!(
            agent["name"] == name
                && agent["agent"].as_str().is_some()
                && agent["terminal_id"].as_str().is_some(),
            "Herdr queue target is not a named agent"
        );
        let raw = command(
            session,
            &[
                "agent", "read", name, "--source", "visible", "--format", "ansi",
            ],
            Duration::from_secs(10),
        )?;
        anyhow::ensure!(
            crate::composing::draft(agent["agent"].as_str().unwrap_or_default(), &raw).as_deref()
                == Some(""),
            "Herdr composer is nonempty or cannot be proven empty"
        );
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let path = queue_dir()?.join(format!("{key}-{stamp:032}-{}.json", uuid::Uuid::new_v4()));
        let staging = path.with_extension("new");
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&staging)?;
        let roster = crate::poh::roster::Log::new(crate::poh::roster::path()?).read()?;
        let project = roster
            .entries
            .get(name)
            .filter(|entry| entry.closed.is_none())
            .map(|entry| &entry.project);
        let mut item = serde_json::json!({"session":session,"to":to,"name":name,"line":line,"text":req.text,"binding":binding(&agent),"project":project,"notice":req.text.starts_with("[pctl] your message")});
        crate::poh::tasks::bind_notice(&mut item)?;
        file.write_all(&serde_json::to_vec(&item)?)?;
        file.sync_all()?;
        std::fs::rename(staging, &path)?;
        std::fs::File::open(path.parent().context("queue parent")?)?.sync_all()?;
        Ok(true)
    })();
    match admission {
        Ok(true) => Outcome::because(
            Verdict::Queued,
            to,
            "kept for the same Herdr agent; delivery waits for an idle empty composer",
        ),
        Ok(false) => {
            let Ok(Some(_lock)) = queue_lock(&key) else {
                return Outcome::because(
                    Verdict::Refused,
                    to,
                    "Herdr recipient is delivering; retry later",
                );
            };
            if pending(&key).is_ok_and(|files| !files.is_empty()) {
                return Outcome::because(
                    Verdict::Refused,
                    to,
                    "Herdr queue changed during admission; retry later",
                );
            }
            send_now(session, to, name, line, req)
        }
        Err(e) => Outcome::because(Verdict::Refused, to, format!("{e:#}")),
    }
}

fn queued_notice_guard(
    path: &std::path::Path,
    item: &Queued,
) -> Result<Option<crate::poh::tasks::NoticeDelivery>> {
    let name = &item.name;
    let notice_guard = match crate::poh::tasks::notice_delivery(
        &serde_json::json!({"task_binding":item.task_binding}),
    ) {
        Ok(guard) => guard,
        Err(error) => {
            queue_record(
                &path.with_extension("deferred-record"),
                &serde_json::to_vec(
                    &serde_json::json!({"reason":format!("deferred_task_notice: {error:#}")}),
                )?,
            )?;
            return Ok(None);
        }
    };
    if let Some(reason) = notice_guard.drop_reason {
        std::fs::rename(path, path.with_extension("dropped"))?;
        queue_record(
            &path.with_extension("dropped-record"),
            &serde_json::to_vec(
                &serde_json::json!({"reason":reason,"task_binding":item.task_binding,"name":name}),
            )?,
        )?;
        return Ok(None);
    }
    Ok(Some(notice_guard))
}

pub(super) fn flush() -> Result<()> {
    let dir = crate::poh::roster::path()?
        .parent()
        .context("Herdr queue parent")?
        .join("messages");
    if !dir.try_exists()? {
        return Ok(());
    }
    let mut paths: Vec<_> = std::fs::read_dir(dir)?
        .filter_map(|p| p.ok().map(|p| p.path()))
        .filter(|p| {
            p.extension()
                .is_some_and(|e| e == "json" || e == "undelivered")
        })
        .collect();
    paths.sort_by_key(|path| {
        (
            path.extension().is_some_and(|e| e == "undelivered"),
            path.clone(),
        )
    });
    let mut held = std::collections::BTreeSet::new();
    for path in paths {
        let item: Queued = match std::fs::read(&path)
            .map_err(anyhow::Error::from)
            .and_then(|raw| Ok(serde_json::from_slice(&raw)?))
        {
            Ok(item) => item,
            Err(_) if !path.try_exists()? => continue,
            Err(e) => {
                match std::fs::rename(&path, path.with_extension("invalid")) {
                    Ok(()) => std::fs::write(
                        path.with_extension("invalid-record"),
                        format!("invalid queue item: {e:#}\n"),
                    )?,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
                continue;
            }
        };
        let (session, to, name, line, text) = (
            &*item.session,
            &*item.to,
            &*item.name,
            &*item.line,
            &*item.text,
        );
        if path.extension().is_some_and(|e| e == "undelivered") {
            notify_undelivered(&path, &item, "retained undelivered item")?;
            continue;
        }
        let key = queue_key(session, name);
        if held.contains(&key) {
            continue;
        }
        let Some(_lock) = queue_lock(&key)? else {
            continue;
        };
        if !path.try_exists()? {
            continue;
        }
        let Some(notice_guard) = queued_notice_guard(&path, &item)? else {
            continue;
        };
        drop(notice_guard);
        let client = match crate::poh::client::Client::for_session(session) {
            Ok(client) => client,
            Err(e) => {
                undelivered(&path, &item, &format!("invalid server selector: {e:#}"))?;
                continue;
            }
        };
        let agent = match client.call(
            "agent.get",
            serde_json::json!({"target":name}),
            Duration::from_secs(2),
        ) {
            Ok(row) => row["agent"].clone(),
            Err(e)
                if e.downcast_ref::<crate::poh::client::ApiError>()
                    .is_some_and(|e| e.code == "agent_not_found") =>
            {
                if resting(name).is_some() {
                    held.insert(key);
                } else {
                    let closed = crate::poh::roster::Log::new(crate::poh::roster::path()?)
                        .read()?
                        .entries
                        .get(name)
                        .is_some_and(|entry| entry.closed.is_some());
                    undelivered(
                        &path,
                        &item,
                        if closed {
                            "the session was closed while the message was held"
                        } else {
                            "named recipient is no longer live"
                        },
                    )?;
                }
                continue;
            }
            Err(_) => {
                held.insert(key);
                continue;
            }
        };
        let roster = crate::poh::roster::Log::new(crate::poh::roster::path()?).read()?;
        let same_project = item.project.as_ref().is_some_and(|project| {
            roster
                .entries
                .get(name)
                .is_some_and(|entry| entry.closed.is_none() && entry.project == *project)
        });
        if agent["agent"].is_null() {
            held.insert(key);
            continue;
        }
        if let Some(expected) = &item.conversation {
            match crate::poh::native_conversation(&client, &agent).as_deref() {
                // Not reported yet: the harness has not shown which conversation it runs.
                None => {
                    held.insert(key);
                    continue;
                }
                Some(reported) if reported != expected => {
                    undelivered(
                        &path,
                        &item,
                        &format!(
                            "the restored session reports conversation {reported}, not {expected} that the message was held for"
                        ),
                    )?;
                    continue;
                }
                Some(_) => {}
            }
        }
        if (item.project.is_some() || binding(&agent) != item.binding) && !same_project {
            undelivered(
                &path,
                &item,
                "the name no longer belongs to a live managed session in the queued project",
            )?;
            continue;
        }
        if occupant(session, name)
            .and_then(|o| empty(session, &o))
            .is_err()
        {
            held.insert(key);
            continue;
        }
        let Some(_notice_guard) = queued_notice_guard(&path, &item)? else {
            continue;
        };
        // Claim before input. A crash, mixed paste or unknown Enter can never replay this file.
        let claimed = path.with_extension("claimed");
        std::fs::rename(&path, &claimed)?;
        std::fs::File::open(claimed.parent().context("queue parent")?)?.sync_all()?;
        let req = Request {
            to: to.into(),
            text: text.into(),
            wait: false,
            context: None,
            from_line: None,
            herdr: None,
        };
        let outcome = send_now_guarded(session, to, name, line, &req);
        if outcome.result == Verdict::Refused {
            std::fs::rename(claimed, path)?;
            held.insert(key);
        } else {
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(claimed.with_extension("receipt"))?;
            file.write_all(&serde_json::to_vec(&outcome.json())?)?;
            file.sync_all()?;
        }
    }
    Ok(())
}

fn send_now(session: &str, to: &str, name: &str, line: &str, req: &Request) -> Outcome {
    let guard = (|| -> Result<_> {
        let mut item = serde_json::json!({"text":req.text});
        crate::poh::tasks::bind_notice(&mut item)?;
        crate::poh::tasks::notice_delivery(&item)
    })();
    let guard = match guard {
        Ok(guard) => guard,
        Err(error) => {
            return Outcome::because(
                Verdict::Refused,
                to,
                format!("deferred_task_notice: {error:#}"),
            );
        }
    };
    if let Some(reason) = guard.drop_reason {
        return Outcome::because(Verdict::Refused, to, reason);
    }
    send_now_guarded(session, to, name, line, req)
}

fn send_now_guarded(session: &str, to: &str, name: &str, line: &str, req: &Request) -> Outcome {
    let preflight = (|| -> Result<Occupant> {
        let mut first = occupant(session, name)?;
        empty(session, &first)?;
        let second = occupant(session, name)?;
        ensure!(second == first, "Herdr occupant changed during preflight");
        if second.admission == SendState::Unconfirmed {
            first.admission = SendState::Unconfirmed;
        }
        empty(session, &first)?;
        Ok(first)
    })();
    let o = match preflight {
        Ok(o) => o,
        Err(e) => return Outcome::because(Verdict::Refused, to, format!("{e:#}")),
    };
    admitted(send_bound(session, to, name, line, req, &o), o.admission)
}

fn send_bound(
    session: &str,
    to: &str,
    name: &str,
    line: &str,
    req: &Request,
    o: &Occupant,
) -> Outcome {
    let text = match payload(line, req) {
        Ok(text) => text,
        Err(e) => return Outcome::because(Verdict::Refused, to, format!("{e:#}")),
    };
    let paste = format!("\x1b[200~{text}\x1b[201~");
    // Separate paste and Enter so a late person draft is observed and left unsubmitted.
    if let Err(e) = command(
        session,
        &["pane", "send-text", &o.pane, &paste],
        Duration::from_secs(10),
    ) {
        return Outcome::because(
            Verdict::OutcomeUnknown,
            to,
            format!("{e:#}; paste attempted once; do not replay"),
        );
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match occupant(session, name) {
            Ok(current) if current == *o => {}
            _ => {
                return Outcome::because(
                    Verdict::MixedDraft,
                    to,
                    "mixed: occupant changed after paste; left unsubmitted",
                );
            }
        }
        let raw = match screen(session, o) {
            Ok(raw) => raw,
            Err(e) => {
                return Outcome::because(
                    Verdict::OutcomeUnknown,
                    to,
                    format!("{e:#}; paste may be present; no Enter or replay"),
                );
            }
        };
        let actual = crate::composing::draft(&o.kind, &raw);
        if actual.as_deref().is_some_and(|s| !s.is_empty()) {
            if crate::composing::mixed(&o.kind, &raw, &text) {
                return Outcome::because(
                    Verdict::MixedDraft,
                    to,
                    "mixed: composer contains other text; left unsubmitted",
                );
            }
            if crate::session::screen_status(&o.kind, &raw, "") != "idle"
                || !matches!(occupant(session, name), Ok(ref current) if current == o)
            {
                return Outcome::because(
                    Verdict::MixedDraft,
                    to,
                    "mixed: target changed after paste; left unsubmitted",
                );
            }
            // PCTL parity: the final read and Enter are separate operations. A person can
            // still type in that window; Herdr has no conditional PTY submission operation.
            if let Err(e) = command(
                session,
                &["pane", "send-keys", &o.pane, "enter"],
                Duration::from_secs(10),
            ) {
                return Outcome::because(
                    Verdict::OutcomeUnknown,
                    to,
                    format!("{e:#}; Enter attempted once; do not replay"),
                );
            }
            break;
        }
        if Instant::now() >= deadline {
            return Outcome::because(
                Verdict::OutcomeUnknown,
                to,
                "paste not observed in a recognized composer; no Enter or replay",
            );
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let mut out = Outcome::new(Verdict::TypedUnconfirmed, to);
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match same_after_enter(session, o) {
            Ok(a) => {
                if matches!(a["agent_status"].as_str(), Some("working" | "blocked")) {
                    out.result = Verdict::Reached;
                    break;
                }
            }
            Err(e) => {
                return Outcome::because(
                    Verdict::OutcomeUnknown,
                    to,
                    format!("{e:#}; Enter was attempted; do not replay"),
                );
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    if req.wait {
        match command(
            session,
            &["agent", "wait", &o.pane, "--timeout", "120000"],
            Duration::from_secs(122),
        ) {
            Ok(_) => match command(
                session,
                &["agent", "read", &o.pane, "--source", "visible"],
                Duration::from_secs(10),
            ) {
                Ok(reply) => match same_after_enter(session, o) {
                    Ok(_) => out.reply = Some(reply),
                    Err(e) => {
                        return Outcome::because(
                            Verdict::OutcomeUnknown,
                            to,
                            format!("{e:#}; reply discarded; do not replay"),
                        );
                    }
                },
                Err(e) => out.note = Some(format!("sent; reply unavailable: {e:#}")),
            },
            Err(e) => out.note = Some(format!("sent; wait ended: {e:#}")),
        }
    }
    out
}
