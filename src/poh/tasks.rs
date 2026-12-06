use super::{
    Sessions, actor, harness,
    ledger::{
        Access, Executor, Report, Run, Task, TaskRecord, Terminal, Told, Turn, TurnKind, Usage,
        Verdict,
    },
    now, process,
    roster::{Event, Log, Outcome, Roster},
    runner, storage,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

pub struct Start<'a> {
    pub brief: &'a Path,
    pub worker: &'a str,
    pub access: Option<Access>,
    pub deny_read: &'a [PathBuf],
    pub dry_run: bool,
    pub lock: Option<&'a str>,
    pub lock_wait: bool,
    pub net: bool,
    pub writable: &'a [PathBuf],
    pub writable_control: &'a [PathBuf],
    pub cwd: Option<&'a Path>,
    pub project_root: Option<&'a Path>,
    pub worktree: Option<&'a str>,
    pub goal: Option<&'a str>,
    pub why: &'a str,
    pub timeout_s: u64,
    pub start_timeout_s: u64,
    pub quiet_after_s: u64,
    pub loop_after: u32,
    pub loop_window_s: u64,
    pub executor: Executor,
    pub unit: Option<&'a str>,
    pub parent: Option<&'a str>,
    pub judge: bool,
}
pub const WORKER_PREAMBLE: &str = "You are a headless worker run (PCTL_RUN is set), started by a project main. Rules in global or project instruction files that address a session or a main do not apply to you: do not create or edit STATE files, shared memory or project notes, do not message other agents or the person, do not start sessions. Your output is the files the brief names and result.json. If you need a decision, end with status needs_input.";

#[derive(Clone, Deserialize, Serialize)]
struct NoticeBinding {
    task: String,
    transition: String,
}
#[derive(Deserialize, Serialize)]
struct NoticePublication {
    #[serde(flatten)]
    binding: NoticeBinding,
    text: String,
}
#[derive(Default, Deserialize)]
struct QueuedNotice {
    #[serde(default)]
    task_binding: Option<NoticeBinding>,
}
pub(crate) fn bind_notice(item: &mut Value) -> Result<()> {
    if let Some(value) = std::env::var_os("PCTL_TASK_NOTICE") {
        let publication: NoticePublication =
            serde_json::from_str(value.to_str().context("invalid task notice binding")?)?;
        ensure!(
            !publication.text.is_empty(),
            "empty task notice publication"
        );
        // Delivery helpers can inherit this environment while publishing unrelated feedback.
        if !item["text"]
            .as_str()
            .is_some_and(|text| text.ends_with(&publication.text))
        {
            return Ok(());
        }
        let binding = publication.binding;
        uuid::Uuid::parse_str(&binding.task).context("invalid task notice id")?;
        ensure!(
            !binding.transition.is_empty()
                && binding.transition.len() <= 128
                && !binding.transition.chars().any(char::is_control),
            "invalid task notice transition"
        );
        item["task_binding"] = serde_json::to_value(binding)?;
    }
    Ok(())
}
pub(crate) struct NoticeDelivery {
    pub drop_reason: Option<&'static str>,
    _ledger: Option<super::roster::LockedLog>,
}
pub(crate) fn notice_delivery(item: &Value) -> Result<NoticeDelivery> {
    let queued: QueuedNotice = Deserialize::deserialize(item)?;
    let Some(binding) = queued.task_binding else {
        return Ok(NoticeDelivery {
            drop_reason: None,
            _ledger: None,
        });
    };
    let log = Log::new(super::roster::path()?).lock()?;
    let closed = log
        .read()?
        .tasks
        .get(&binding.task)
        .is_some_and(|r| r.verdict().is_some());
    Ok(NoticeDelivery {
        drop_reason: closed.then_some("task closed"),
        // Close and the guarded paste must have one order, even if the input check takes time.
        _ledger: (!closed).then_some(log),
    })
}

pub fn reconcile(herdr: bool) -> Result<()> {
    if herdr {
        Sessions::from_env()?.reconcile()?;
    } else {
        let path = super::roster::path()?;
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::create_dir_all(path.parent().context("roster parent")?)?;
        let coordination = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path.with_extension("reconcile-lock"))?;
        fs2::FileExt::lock_exclusive(&coordination)?;
        let log = Log::new(path.clone());
        let mut roster = log.read()?;
        reconcile_tasks(&mut roster)?;
        notify(&roster, None)?;
        super::inbox::notify(&roster, None)?;
    }
    Ok(())
}
pub(super) fn reconcile_tasks(roster: &mut Roster) -> Result<()> {
    for record in roster.tasks.values_mut() {
        if record.pending_follow.is_some()
            && record.turn().is_some_and(|t| t.ended.is_some())
            && let Some(_guard) = storage::turn_lock(&record.task.id, false)?
        {
            let latest = storage::record(&record.task.id)?;
            if latest.pending_follow.is_some() && latest.turn().is_some_and(|t| t.ended.is_some()) {
                dispatch_pending(
                    &record.task.id,
                    std::env::var("PCTL_RUNTIME").as_deref() == Ok("herdr"),
                )?;
                *record = storage::record(&record.task.id)?;
            }
        }

        if let Some(mut turn) = record.turn().filter(|t| t.ended.is_none()).cloned()
            && !storage::busy(record)?
        {
            // The per-task lock also protects a launch being committed by its caller.
            let Some(_guard) = storage::turn_lock(&record.task.id, false)? else {
                continue;
            };
            let latest = storage::record(&record.task.id)?;
            if latest
                .turn()
                .is_none_or(|t| t.n != turn.n || t.ended.is_some())
                || storage::busy(&latest)?
            {
                continue;
            }
            turn.t = now();
            turn.ended = Some(now());
            turn.terminal = Some(Terminal::Lost);
            let run = record.run().context("task has no run")?;
            let usage = Usage {
                t: now(),
                task: record.task.id.clone(),
                attempt: turn.attempt,
                n: turn.n,
                host: runner::hostname()?,
                harness: run.harness.clone(),
                model_requested: run.model.clone(),
                effort: run.effort.clone(),
                wall_s: now().saturating_sub(turn.started) as f64,
                conversation: turn.conversation.clone(),
                ..Usage::default()
            };
            storage::append(&[Event::Turn(turn.clone()), Event::Usage(usage.clone())])?;
            record.turns.push(turn);
            record.usage.push(usage);
        }
    }
    Ok(())
}
fn transition(turn: &Turn, report: Option<&Report>) -> Option<String> {
    let terminal = turn.terminal?;
    let kind = match report {
        Some(result) => serde_json::to_value(result.status).ok()?,
        None => serde_json::to_value(terminal).ok()?,
    };
    Some(format!("{}/{}/{}", turn.attempt, turn.n, kind.as_str()?))
}
struct Notice {
    attempt: u32,
    n: u32,
    transition: String,
    text: String,
    receipt: String,
    summary: String,
}
fn pending_notices(record: &TaskRecord) -> Result<Vec<Notice>> {
    let mut notices = vec![];
    if record.verdict().is_some() {
        return Ok(notices);
    }
    for (index, quiet) in record.quiet.iter().enumerate() {
        let elapsed = quiet.t.saturating_sub(quiet.since);
        let minutes = if elapsed.is_multiple_of(60) {
            (elapsed / 60).to_string()
        } else {
            format!("{:.2}", elapsed as f64 / 60.0)
        };
        notices.push(Notice {
            attempt: quiet.attempt,
            n: quiet.n,
            transition: format!("{}/{}/quiet/{index}", quiet.attempt, quiet.n),
            receipt: format!("notice-quiet-{index}.json"),
            text: "quiet".into(),
            summary: format!("quiet for {minutes} min; {}", quiet.last_progress),
        });
    }
    for signal in &record.loops {
        notices.push(Notice {
            attempt: signal.attempt,
            n: signal.n,
            transition: format!("{}/{}/loop", signal.attempt, signal.n),
            receipt: "notice-loop.json".into(),
            text: "loop".into(),
            summary: format!("{} compactions without tool use", signal.compactions),
        });
    }
    for pair in record.phases.windows(2) {
        if matches!(pair[0].phase, super::ledger::Phase::WaitingLock { .. })
            && pair[0].attempt == pair[1].attempt
            && pair[0].n == pair[1].n
            && pair[1].phase == super::ledger::Phase::Active
        {
            let phase = &pair[1];
            notices.push(Notice {
                attempt: phase.attempt,
                n: phase.n,
                transition: format!("{}/{}/started", phase.attempt, phase.n),
                text: "started".into(),
                summary: "named lock acquired; task started".into(),
                receipt: "notice-started.json".into(),
            });
        }
    }
    for (index, error) in record.follow_errors.iter().enumerate() {
        if let Some(turn) = record.turn() {
            notices.push(Notice {
                attempt: turn.attempt,
                n: turn.n,
                transition: format!("queued_failed/{index}"),
                text: "failed".into(),
                summary: error.reason.clone(),
                receipt: format!("notice-queued-failed-{index}.json"),
            });
        }
    }
    let completed: std::collections::BTreeMap<_, _> = record
        .turns
        .iter()
        .filter(|t| t.ended.is_some())
        .map(|t| ((t.attempt, t.n), t))
        .collect();
    for turn in completed.values() {
        if record.pending_follow.is_some()
            && record
                .turn()
                .is_some_and(|t| t.attempt == turn.attempt && t.n == turn.n)
        {
            continue;
        }

        let result = record
            .results
            .iter()
            .rev()
            .find(|r| r.attempt == turn.attempt && r.n == turn.n);
        if let Some(transition) = transition(turn, result) {
            notices.push(Notice {
                attempt: turn.attempt,
                n: turn.n,
                transition,
                text: result
                    .map(|r| serde_json::to_value(r.status))
                    .transpose()?
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_else(|| {
                        format!("{terminal:?}", terminal = turn.terminal.unwrap()).to_lowercase()
                    }),
                summary: result
                    .map(|r| r.question.as_deref().unwrap_or(&r.summary).to_owned())
                    .unwrap_or_else(|| format!("run ended {:?}", turn.terminal)),
                receipt: "notice.json".into(),
            });
        }
    }
    notices.retain(|notice| {
        !record
            .told
            .iter()
            .any(|t| t.transition == notice.transition)
    });
    Ok(notices)
}
pub(super) fn notify(roster: &Roster, sessions: Option<(&Sessions, &[Value])>) -> Result<()> {
    struct Delivery {
        task: String,
        ask: Option<String>,
        transition: String,
        n: u32,
        worker: String,
        text: String,
        summary: String,
        full: Value,
    }
    let mut groups = std::collections::BTreeMap::<String, Vec<Delivery>>::new();
    for record in roster.tasks.values() {
        let notices = pending_notices(record)?;
        if notices.is_empty() {
            continue;
        }
        let Some(target) = super::projects::main_target(roster, &record.task.project)? else {
            continue;
        };
        let main = target["name"]
            .as_str()
            .context("main target name")?
            .to_owned();
        if sessions.is_none() || target["runtime"] == "tmux" {
            for notice in notices {
                notify_tmux(record, &notice, &main, target["runtime"] == "herdr")?;
            }
        } else {
            for notice in notices {
                groups.entry(main.clone()).or_default().push(Delivery {
                    task: record.task.id.clone(),
                    ask: None,
                    transition: notice.transition,
                    n: notice.n,
                    worker: record.run().map_or("worker", |r| r.harness.as_str()).into(),
                    text: notice.text,
                    summary: notice_summary(&record.task.goal, &notice.summary),
                    full: serde_json::to_value(record)?,
                });
            }
        }
    }
    if sessions.is_some() {
        for item in roster
            .inbox
            .values()
            .filter(|i| i.answer.is_some() && !i.told)
        {
            if let Some(target) = super::projects::main_target(roster, &item.ask.project)?
                && target["runtime"] == "herdr"
            {
                let main = target["name"]
                    .as_str()
                    .context("main target name")?
                    .to_owned();
                groups.entry(main).or_default().push(Delivery {
                    task: item.ask.id.clone(),
                    ask: Some(item.ask.id.clone()),
                    transition: "answer".into(),
                    n: 0,
                    worker: "inbox".into(),
                    text: "answer".into(),
                    summary: item.answer.as_ref().context("answer")?.text.clone(),
                    full: json!({"ask":item.ask,"answer":item.answer}),
                });
            }
        }
    }
    if let Some((sessions, agents)) = sessions {
        for (main, entries) in groups {
            if !agents.iter().any(|a| {
                a["name"] == main
                    && matches!(a["agent_status"].as_str(), Some("idle" | "done"))
                    && a["interactive_ready"] != false
                    && a["launch_pending"] != true
            }) {
                continue;
            }
            sessions.guarded_notice_with(roster, agents, &main, || {
                let log = Log::new(super::roster::path()?).lock()?;
                let latest = log.read()?;
                let entries: Vec<_> = entries.iter().filter(|n| {
                    if let Some(ask) = &n.ask {
                        latest.inbox.get(ask).is_some_and(|i| !i.told)
                    } else {
                        latest.tasks.get(&n.task).is_some_and(|r| r.verdict().is_none()
                            && !r.told.iter().any(|t| t.transition == n.transition))
                    }
                }).collect();
                if entries.is_empty() { return Ok(None); }
            let folder = if let Some(record) = entries
                .iter()
                .find(|e| e.ask.is_none())
                .and_then(|e| roster.tasks.get(&e.task))
            {
                let turn = record.turn().context("notice task has no turn")?;
                storage::directory(&record.task.id, turn.attempt, turn.n)?
            } else {
                super::roster::path()?
                    .parent()
                    .context("ledger parent")?
                    .join("inbox-receipts")
            };
            storage::private_dir(&folder)?;
            use sha2::{Digest, Sha256};
            let key = entries
                .iter()
                .map(|n| format!("{}:{}", n.task, n.transition))
                .collect::<Vec<_>>()
                .join(";");
            let hash = format!("{:x}", Sha256::digest(key.as_bytes()));
            let path = folder.join(format!("n{}.json", &hash[..8]));
            let full: Vec<_> = entries.iter().map(|n| json!({"task":n.task,"transition":n.transition,"summary":n.summary,"record":n.full})).collect();
            if !path.exists() {
                storage::write_new(&path, &serde_json::to_vec_pretty(&full)?)?;
            }
            let items: Vec<_> = entries
                .iter()
                .map(|n| super::notice::Item {
                    task: &n.task,
                    worker: &n.worker,
                    transition: &n.text,
                    summary: &n.summary,
                })
                .collect();
            let text = super::notice::build(&items, &path)?;
                let events: Vec<_> = entries
                    .iter()
                    .map(|n| {
                        Event::Told(Told {
                            t: now(),
                            task: if n.ask.is_some() {
                                String::new()
                            } else {
                                n.task.clone()
                            },
                            ask: n.ask.clone(),
                            transition: n.transition.clone(),
                            n: n.n,
                        })
                    })
                    .collect();
                drop(log);
                Ok(Some((text, move || {
                    let mut log = Log::new(super::roster::path()?).lock()?;
                    let latest = log.read()?;
                    if entries.iter().any(|n| {
                        if let Some(ask) = &n.ask {
                            latest.inbox.get(ask).is_none_or(|i| i.told)
                        } else {
                            latest.tasks.get(&n.task).is_none_or(|r| r.verdict().is_some()
                                || r.told.iter().any(|t| t.transition == n.transition))
                        }
                    }) { return Ok(false); }
                    log.append_many(&events)?;
                    Ok(true)
                })))
            })?;
        }
    }
    Ok(())
}
pub(super) fn legacy(args: &[&str]) -> Result<Value> {
    legacy_job(args, None)
}
pub(crate) fn legacy_job(args: &[&str], job: Option<(&str, &Path)>) -> Result<Value> {
    legacy_bound(args, job, None)
}
fn legacy_bound(
    args: &[&str],
    job: Option<(&str, &Path)>,
    notice: Option<&NoticeBinding>,
) -> Result<Value> {
    let mut command = mdv::process::command(std::env::current_exe()?);
    command
        .arg("--state")
        .arg(super::projects::state_path())
        .args(args)
        .env("PCTL_RUNTIME", "tmux")
        .env_remove("PCTL_RUN")
        .env_remove("PCTL_TASK_NOTICE")
        .stdin(Stdio::null());
    if let Some(notice) = notice {
        command.env(
            "PCTL_TASK_NOTICE",
            serde_json::to_string(&NoticePublication {
                binding: notice.clone(),
                text: args.last().context("notice has no text")?.to_string(),
            })?,
        );
    }
    for key in ["HERDR_PANE_ID", "HERDR_ENV", "MSG_HERDR_SESSION"] {
        command.env_remove(key);
    }
    if args.first() != Some(&"msg") {
        command
            .env_remove("HERDR_SESSION")
            .env_remove("HERDR_SOCKET_PATH");
    }
    if args.first() == Some(&"msg") {
        for key in [
            "PCTL_AGENT_ID",
            "PCTL_RUN_ID",
            "PCTL_PROJECT_ID",
            "PCTL_EVENT_FILE",
        ] {
            command.env_remove(key);
        }
    }
    if let Some((name, cwd)) = job {
        // msg already names detached jobs from this marker; remove inherited screen identity
        // so a runner is attributed to its own task, not the screen that launched it.
        command
            .env("XPC_SERVICE_NAME", name)
            .env_remove("CODEX_THREAD_ID")
            .current_dir(cwd);
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = match process::Helper::spawn(&mut command) {
        Ok(child) => child,
        Err(error) if job.is_some() => {
            // A spawn error sent no input. A moved worker directory must not prevent its notice.
            process::Helper::spawn(command.current_dir("/")).with_context(|| {
                format!("notice launch failed in worker directory: {error}; fallback launch failed")
            })?
        }
        Err(error) => return Err(error.into()),
    };
    let output = child.wait_with_output()?;
    if args.first() != Some(&"msg") {
        ensure!(
            output.status.success(),
            "legacy command refused: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    serde_json::from_slice(&output.stdout).context("legacy command returned invalid JSON")
}

fn notice_sender(record: &TaskRecord, attempt: u32) -> Result<String> {
    let run = record
        .runs
        .iter()
        .find(|r| r.attempt == attempt)
        .context("notice has no run")?;
    Ok(format!("task:{}:{}", &record.task.id[..8], run.harness))
}
pub(crate) fn reopen_job_notice(text: &str, to: &str) -> Result<bool> {
    let evidence = Path::new(text.lines().last().context("job notice evidence path")?);
    let root = std::fs::canonicalize(super::roster::path()?.parent().context("ledger parent")?)?;
    let canonical = std::fs::canonicalize(evidence)?;
    if canonical.parent() == Some(root.join("inbox-receipts").as_path()) {
        return super::inbox::reopen_notice(text, evidence, to);
    }
    ensure!(
        canonical.starts_with(root.join("runs")),
        "job notice evidence is outside its private record store"
    );
    let record: TaskRecord = serde_json::from_slice(&std::fs::read(evidence)?)?;
    for notice in pending_notices(&record)? {
        if evidence
            .file_name()
            .is_none_or(|n| n != format!("full-{}", notice.receipt).as_str())
        {
            continue;
        }
        let run = record
            .runs
            .iter()
            .find(|r| r.attempt == notice.attempt)
            .context("notice run")?;
        let expected = super::notice::build(
            &[super::notice::Item {
                task: &record.task.id,
                worker: &run.harness,
                transition: &notice.text,
                summary: &notice_summary(&record.task.goal, &notice.summary),
            }],
            evidence,
        )?;
        ensure!(
            expected == text,
            "queued job notice does not match its task evidence"
        );
        return super::notice::reopen(
            &evidence
                .parent()
                .context("notice folder")?
                .join(&notice.receipt),
            &record.task.id,
            None,
            &notice.transition,
            to,
        );
    }
    anyhow::bail!("queued job notice has no matching transition")
}
fn notify_tmux(record: &TaskRecord, notice: &Notice, main: &str, herdr: bool) -> Result<()> {
    if !herdr && !reserve_notice(record, &notice.transition, notice.n)? {
        return Ok(());
    }
    let sender = notice_sender(record, notice.attempt)?;
    let run = record
        .runs
        .iter()
        .find(|r| r.attempt == notice.attempt)
        .context("notice has no run")?;
    let folder = storage::directory(&record.task.id, notice.attempt, notice.n)?;
    let details = folder.join(format!("full-{}", notice.receipt));
    storage::replace(&details, &serde_json::to_vec_pretty(record)?)?;
    let text = super::notice::build(
        &[super::notice::Item {
            task: &record.task.id,
            worker: &run.harness,
            transition: &notice.text,
            summary: &notice_summary(&record.task.goal, &notice.summary),
        }],
        &details,
    )?;
    let binding = NoticeBinding {
        task: record.task.id.clone(),
        transition: notice.transition.clone(),
    };
    if herdr {
        super::notice::deliver(
            &folder.join(&notice.receipt),
            || {
                legacy_bound(
                    &["msg", main, &text],
                    Some((&sender, &run.cwd)),
                    Some(&binding),
                )
            },
            || reserve_notice(record, &notice.transition, notice.n),
        )?;
        return Ok(());
    }
    let receipt = legacy_bound(
        &["msg", main, &text],
        Some((&sender, &run.cwd)),
        Some(&binding),
    )?;
    let folder = storage::directory(&record.task.id, notice.attempt, notice.n)?;
    storage::write_new(
        &folder.join(&notice.receipt),
        &serde_json::to_vec_pretty(&receipt)?,
    )?;
    Ok(())
}

fn reserve_notice(record: &TaskRecord, transition: &str, n: u32) -> Result<bool> {
    let mut log = Log::new(super::roster::path()?).lock()?;
    if log
        .read()?
        .tasks
        .get(&record.task.id)
        .is_none_or(|r| r.verdict().is_some() || r.told.iter().any(|t| t.transition == transition))
    {
        return Ok(false);
    }
    log.append(&Event::Told(Told {
        t: now(),
        task: record.task.id.clone(),
        ask: None,
        transition: transition.into(),
        n,
    }))?;
    Ok(true)
}
fn selection(worker: &str) -> Result<(&str, &str, &str)> {
    let parts: Vec<_> = worker.splitn(3, ':').collect();
    ensure!(
        parts.len() >= 2 && !parts[1].is_empty(),
        "worker must be harness:model[:effort]"
    );
    harness::get(parts[0])?;
    let effort = parts.get(2).copied().unwrap_or("low");
    ensure!(!effort.is_empty(), "worker effort is empty");
    Ok((parts[0], parts[1], effort))
}
fn goal(explicit: Option<&str>, brief: &str, why: &str) -> Result<String> {
    let key_value = |line: &str| {
        line.split_once(':').is_some_and(|(key, _)| {
            !key.is_empty()
                && key
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        })
    };
    let line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some(explicit) = explicit {
        ensure!(
            !explicit.trim().is_empty()
                && !explicit.chars().any(char::is_control)
                && explicit.chars().count() <= 100,
            "goal must contain 1..100 characters on one line without controls"
        );
        return Ok(line(explicit).chars().take(100).collect());
    }
    let doc = mdv::parse(brief);
    for block in &doc.blocks {
        if matches!(block.kind, mdv::Kind::Heading { .. })
            && let Some(heading) = block
                .heading_path
                .last()
                .filter(|s| !s.is_empty() && !s.chars().any(char::is_control) && !key_value(s))
        {
            return Ok(line(heading).chars().take(100).collect());
        }
    }
    let fallback = line(why);
    Ok(
        if why.chars().any(char::is_control) || fallback.is_empty() || key_value(&fallback) {
            "Task".into()
        } else {
            fallback.chars().take(100).collect()
        },
    )
}
fn notice_summary(goal: &str, summary: &str) -> String {
    format!("{summary}; {}", goal.chars().take(40).collect::<String>())
}
pub fn start(options: Start<'_>, herdr: bool) -> Result<Value> {
    let (harness, model, effort) = selection(options.worker)?;
    ensure!(
        options.executor == Executor::Headless,
        "screen workers are not supported yet; use task open to look at a run"
    );

    ensure!(
        options.timeout_s > 0 && options.timeout_s <= 7 * 24 * 3600,
        "timeout must be positive and at most 7 days"
    );
    ensure!(
        options.quiet_after_s <= 7 * 24 * 3600,
        "quiet-after must be at most 7 days"
    );
    ensure!(
        options.start_timeout_s > 0 && options.start_timeout_s <= 7 * 24 * 3600,
        "start-timeout must be positive and at most 7 days"
    );
    ensure!(
        options.loop_window_s > 0 && options.loop_window_s <= 7 * 24 * 3600,
        "loop-window must be positive and at most 7 days"
    );
    if !options.dry_run {
        reconcile(herdr)?;
    }
    let brief = std::fs::canonicalize(options.brief).context("brief file")?;
    let text = std::fs::read_to_string(&brief)?;
    let goal = goal(options.goal, &text, options.why)?;
    ensure!(
        !text.trim().is_empty() && text.len() <= 1024 * 1024,
        "brief must contain 1..1048576 bytes of UTF-8"
    );
    let log = Log::new(super::roster::path()?);
    let roster = log.read()?;
    let cwd = std::fs::canonicalize(options.cwd.unwrap_or(&std::env::current_dir()?))?;
    ensure!(cwd.is_dir(), "cwd is not a folder");
    let agents = if herdr {
        Sessions::from_env()?.agents()?
    } else {
        vec![]
    };
    let by = actor::caller(&agents)?;
    let legacy_project = if !herdr && std::env::var_os("PCTL_AGENT_ID").is_some() {
        let me = legacy(&["session", "whoami"])?;
        let row = legacy(&[
            "session",
            "get",
            me["name"].as_str().context("legacy caller name")?,
        ])?;
        row["project"].as_str().map(str::to_owned)
    } else {
        None
    };
    let project = legacy_project
        .or_else(|| roster.entries.get(&by).map(|e| e.project.clone()))
        .or_else(|| {
            roster
                .projects
                .iter()
                .chain(
                    roster
                        .entries
                        .values()
                        .map(|entry| (&entry.project, &entry.cwd)),
                )
                .filter(|(_, root)| cwd.starts_with(root))
                .max_by_key(|(_, root)| root.components().count())
                .map(|(name, _)| name.clone())
        })
        .or_else(|| {
            super::projects::git_root(&cwd)
                .and_then(|p| p.file_name().and_then(|s| s.to_str()).map(str::to_owned))
        })
        .or_else(|| cwd.file_name().and_then(|s| s.to_str()).map(str::to_owned))
        .context("project has no name")?;
    let author_conversation = agents
        .iter()
        .find(|a| a["name"] == by)
        .and_then(super::conversation)
        .map(str::to_owned)
        .or_else(|| std::env::var("CODEX_THREAD_ID").ok());
    let parent = options.parent.map(storage::resolve).transpose()?;
    if let Some(unit) = options.unit {
        ensure!(
            !unit.trim().is_empty() && unit.len() <= 128 && !unit.chars().any(char::is_control),
            "invalid unit id"
        );
    }
    if options.judge
        && let Some(parent) = parent.as_ref().and_then(|id| roster.tasks.get(id))
    {
        ensure!(
            std::env::var("PCTL_RUN")
                .ok()
                .is_none_or(|r| r.split('/').next() != Some(parent.task.id.as_str()))
                && author_conversation
                    .as_deref()
                    .is_none_or(
                        |c| parent.turn().and_then(|t| t.conversation.as_deref()) != Some(c)
                    ),
            "judge must be a fresh conversation, separate from its parent author conversation"
        );
    }
    let root = super::projects::resolve(&roster, &project, &cwd, options.project_root)?;
    let (profile, access_profile) = super::access_profile::load(&root)?;
    profile.check()?;
    if let Some(name) = options.lock {
        super::locks::validate(name)?;
        ensure!(
            profile.locks.is_empty() || profile.locks.iter().any(|lock| lock == name),
            "lock is not declared in the project access profile"
        );
    }
    let access = options.access.or(profile.access).unwrap_or(Access::Folder);
    super::access::supported(access)?;
    let writable = profile.grants(options.writable)?;
    let deny_read = super::access_profile::deny(options.deny_read)?;
    let writable_control =
        super::access::validate_writable_control(&root, options.writable_control)?;
    if options.dry_run {
        let native = harness::get(harness)?.boundary == harness::Boundary::Native;
        let planned = options
            .worktree
            .map(|name| super::worktrees::plan(&root, name))
            .transpose()?;
        if let Some(plan) = &planned {
            ensure!(!plan.path.exists(), "worktree path already exists");
            let clean = mdv::process::command("git")
                .arg("-C")
                .arg(&root)
                .args(["status", "--porcelain"])
                .output()?;
            ensure!(
                clean.status.success() && clean.stdout.is_empty(),
                "worktree creation requires a clean git base"
            );
        }
        let target = planned.as_ref().map_or(cwd.as_path(), |p| p.path.as_path());
        let cwd_writable = access == Access::Open
            || (access == Access::Folder
                && (planned.is_some()
                    || super::access::linked_checkout(&cwd)?
                    || writable.iter().any(|r| target.starts_with(r))));
        let unrestricted = access == Access::Open && deny_read.is_empty();
        let read_rule = if unrestricted {
            "Unrestricted filesystem reads"
        } else if native {
            "Codex native shell OS sandbox enforces the listed denials; the harness/model process and all read tools are not wrapped, so blind evaluation is not enforced for all reads"
        } else if access == Access::Open {
            "sandbox-exec enforces deny_read for the whole harness; other reads are unrestricted"
        } else {
            "sandbox-exec denies protected paths and deny_read for the whole harness; own harness state is excepted; other reads are unrestricted"
        };
        let mut roots = writable.clone();
        if access == Access::Open {
            roots = vec![PathBuf::from("/")];
        } else if cwd_writable && !roots.iter().any(|r| target.starts_with(r)) {
            roots.push(target.to_path_buf());
        }
        let protected = if access == Access::Open {
            vec![]
        } else {
            super::access::protected_paths()?
        };
        let controls = if access == Access::Open {
            super::access::Rules::default()
        } else {
            super::access::project_controls(super::access::ControlScope {
                root: &root,
                writable: &writable_control,
            })?
        };
        return Ok(
            json!({"read_only_control_files":{"label":"read-only control files","enforcement":"OS","paths":controls.read_only.iter().map(|(p,_)|p).collect::<Vec<_>>()},"writable_control":writable_control,"dry_run":true,"worktree":planned,"goal":goal,"worker_preamble":WORKER_PREAMBLE,"harness":harness,"profile":access_profile,"access":access,"cwd":target,"cwd_writable":cwd_writable,
            "cwd_rule":if cwd_writable {"cwd is writable"} else {"cwd is not writable; only the run folder and declared writable roots are writable"},
            "read":{"enforcement":if unrestricted {"policy"} else {"OS"},"rule":read_rule,"protected":protected,"own_state_exceptions":harness::get(harness)?.read_paths()?,"deny_read":deny_read},
            "write":{"enforcement":if access==Access::Open && (!native || options.net) {"policy"} else {"OS"},"rule":if access==Access::Open {"unrestricted writes"}else{"writes restricted to listed roots, private run/temp, required harness state and safe git metadata"},"run_folder":true,"roots":roots,"cwd":cwd_writable,"harness_state":if native {vec![]}else{harness::get(harness)?.state_paths()?}},
            "network":{"enforcement":if native && !(access==Access::Open && options.net && deny_read.is_empty()) {"OS"}else{"policy"},"enabled":options.net},
            "tools":{"enforcement":"policy","project_instructions":true,"web":options.net},"commands":profile.commands,"locks":profile.locks}),
        );
    }
    let worktree = options
        .worktree
        .map(|name| super::worktrees::create(&root, name))
        .transpose()?;
    let cwd = worktree.as_ref().map_or(cwd, |w| w.path.clone());
    if access == Access::Folder
        && !super::access::linked_checkout(&cwd)?
        && !writable.iter().any(|root| cwd.starts_with(root))
    {
        eprintln!(
            "cwd is not writable; only the run folder and declared writable roots are writable (use --worktree NAME or declare cwd in the profile)"
        );
    }
    let id = uuid::Uuid::new_v4().to_string();
    let _lock = storage::turn_lock(&id, false)?.context("task is running")?;
    let folder = storage::directory(&id, 1, 1)?;
    storage::private_dir(&folder)?;
    let mut admission = Log::new(super::roster::path()?).lock()?;
    let latest = admission.read()?;
    ensure!(cwd.is_dir(), "task cwd disappeared before admission");
    super::projects::record(&mut admission, &latest, &project, &root, None)?;
    let waiting = options
        .lock
        .and_then(|name| super::locks::holder(&latest, &project, name, &id));
    ensure!(
        options.lock_wait || waiting.is_none(),
        "lock {} held by task {}",
        options.lock.unwrap_or_default(),
        waiting.map(|r| r.task.id.as_str()).unwrap_or_default()
    );
    let waiting = waiting.is_some();
    let task = Task {
        t: now(),
        id: id.clone(),
        project: project.clone(),
        goal,
        done: text.clone(),
        brief,
        access,
        deny_read,
        access_profile,
        lock: options.lock.map(str::to_owned),
        lock_wait: options.lock_wait,
        lock_order: latest.tasks.len() as u64,
        net: options.net,
        writable,
        project_root: Some(root.clone()),
        writable_control,
        by,
        unit: options.unit.map(str::to_owned),
        parent,
        judge: options.judge,
        brief_sha256: {
            use sha2::{Digest, Sha256};
            format!("{:x}", Sha256::digest(text.as_bytes()))
        },
        author_conversation,
    };
    let mut run = Run {
        t: now(),
        task: id.clone(),
        attempt: 1,
        harness: harness.into(),
        model: model.into(),
        effort: effort.into(),
        why: options.why.into(),
        executor: options.executor,
        cwd: cwd.clone(),
        worktree: worktree.as_ref().map(|w| w.path.clone()),
        runner_pid: 0,
        timeout_s: options.timeout_s,
        start_timeout_s: options.start_timeout_s,
        quiet_after_s: options.quiet_after_s,
        loop_after: options.loop_after,
        loop_window_s: options.loop_window_s,
    };
    let turn = Turn {
        t: now(),
        task: id.clone(),
        attempt: 1,
        n: 1,
        kind: TurnKind::First,
        cwd: Some(cwd.clone()),
        conversation: None,
        started: now(),
        ended: None,
        exit: None,
        terminal: None,
        retry_after: None,
        start_failed: false,
        forced: None,
    };
    prepare(&folder, &task, &turn, &text)?;
    run.runner_pid = process::detach(&id, 1, &folder, herdr)?;
    storage::write_new(
        &folder.join("runner.pid"),
        run.runner_pid.to_string().as_bytes(),
    )?;
    storage::write_new(
        &folder.join("runner.identity"),
        process::birth(run.runner_pid)?
            .context("runner disappeared before admission")?
            .as_bytes(),
    )?;
    admission.append_many(&[Event::Task(task), Event::Run(run), Event::Turn(turn)])?;
    drop(admission);
    storage::write_new(&folder.join("launch"), b"committed\n")?;
    Ok(
        json!({"id":id,"state":if waiting {"waiting"}else{"running"},"lock":options.lock,"worktree":worktree}),
    )
}
fn prepare(folder: &Path, task: &Task, turn: &Turn, text: &str) -> Result<()> {
    storage::private_dir(&folder.join("tmp"))?;
    let result = folder.join("result.json");
    let template = json!({"task":task.id,"attempt":turn.attempt,"n":turn.n,"status":"done | needs_input | failed","summary":"what happened","paths":[],"question":"required for needs_input"});
    let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    let writer = format!(
        "{} task report --file {} --task {} --attempt {} --turn {}",
        quote(&std::env::current_exe()?.to_string_lossy()),
        quote(&result.to_string_lossy()),
        task.id,
        turn.attempt,
        turn.n
    );
    let prompt = format!(
        "{WORKER_PREAMBLE}\n\n{text}\n\nPCTL run contract: write a JSON object to {} before ending this turn. Exact identity and schema: {}. Use exactly one status value. This result file is the only required deliverable when you need input or fail. Do not read harness configuration or credential files.\nRequired publishing method: use the typed command below instead of hand-writing JSON. It validates the schema and writes the file atomically. Replace the summary with your actual report; add --path PATH for each artifact. For needs_input use --status needs_input and add --question QUESTION; for failure use --status failed. Do not end until this command succeeds.\n{writer} --status done --summary 'YOUR ACTUAL SUMMARY'\n",
        result.display(),
        template
    );
    storage::write_new(&folder.join("brief"), prompt.as_bytes())
}
fn follow_cwd(cwd: Option<&Path>) -> Result<Option<PathBuf>> {
    cwd.map(|path| {
        let path = std::fs::canonicalize(path).context("follow cwd")?;
        ensure!(path.is_dir(), "follow cwd is not a directory");
        Ok(path)
    })
    .transpose()
}
pub fn follow(
    id: &str,
    text: &str,
    file: Option<&Path>,
    cwd: Option<&Path>,
    herdr: bool,
) -> Result<Value> {
    let cwd = follow_cwd(cwd)?;
    let _lock = storage::turn_lock(id, false)?
        .context("task has a running turn; follow was refused, not queued")?;
    let record = storage::record(id)?;
    ensure!(
        !storage::busy(&record)?,
        "task has a running turn; follow was refused, not queued"
    );
    ensure!(
        record.pending_follow.is_none(),
        "a queued follow must dispatch first"
    );
    launch_follow(&record, text, file, cwd.as_deref(), herdr, false)
}
fn launch_follow(
    record: &TaskRecord,
    text: &str,
    file: Option<&Path>,
    cwd: Option<&Path>,
    herdr: bool,
    queued: bool,
) -> Result<Value> {
    let id = &record.task.id;
    ensure!(
        !record.task.judge,
        "judge tasks require a fresh conversation; follow is refused"
    );
    let previous = record.turn().context("task has no turn")?;
    let conversation = previous
        .conversation
        .clone()
        .context("task has no resumable conversation")?;
    let mut run = record.run().context("task has no run")?.clone();
    // The runner asks the door again right before it spawns; asking here first refuses at once,
    // naming the holder, instead of in a failed turn. The claim is held until the run is committed.
    let _admitted = super::claim::admit(
        super::claim::On::Headless { herdr },
        &run.harness,
        vec![run.harness.clone()],
        1..1,
        Some(&conversation),
        &mut Default::default(),
    )?;
    // The task's own screen, also before it shows its conversation (its name or its cached terminal).
    if herdr || super::open::has_cache(id)? {
        ensure!(
            !super::open::screen_is_open(
                id,
                previous.conversation.as_deref(),
                &Sessions::from_env()?
            )?,
            "conversation is open on a screen; quit it before following headlessly"
        );
    }
    run.cwd = cwd
        .or(previous.cwd.as_deref())
        .unwrap_or(&run.cwd)
        .to_path_buf();
    let n = previous.n.checked_add(1).context("turn number overflow")?;
    let mut body = text.to_owned();
    if let Some(file) = file {
        body.push('\n');
        body.push_str(&std::fs::read_to_string(file)?);
    }
    ensure!(
        !body.trim().is_empty() && body.len() <= 1024 * 1024,
        "follow text must contain 1..1048576 bytes"
    );
    let folder = storage::directory(id, run.attempt, n)?;
    storage::private_dir(&folder)?;
    let turn = Turn {
        t: now(),
        task: id.into(),
        attempt: run.attempt,
        n,
        kind: TurnKind::Follow,
        cwd: Some(run.cwd.clone()),
        conversation: Some(conversation),
        started: now(),
        ended: None,
        exit: None,
        terminal: None,
        retry_after: None,
        start_failed: false,
        forced: None,
    };
    prepare(&folder, &record.task, &turn, &body)?;
    run.t = now();
    run.runner_pid = process::detach(id, run.attempt, &folder, herdr)?;
    storage::write_new(
        &folder.join("runner.pid"),
        run.runner_pid.to_string().as_bytes(),
    )?;
    storage::write_new(
        &folder.join("runner.identity"),
        process::birth(run.runner_pid)?
            .context("runner disappeared before admission")?
            .as_bytes(),
    )?;
    let mut events = vec![Event::Run(run), Event::Turn(turn.clone())];
    if queued {
        events.push(Event::FollowTaken {
            t: now(),
            task: id.into(),
        });
    }
    storage::append(&events)?;
    storage::write_new(&folder.join("launch"), b"committed\n")?;
    Ok(json!({"id":id,"state":"running","turn":turn.n,"conversation":turn.conversation}))
}
pub fn queue(id: &str, text: &str, file: Option<&Path>, cwd: Option<&Path>) -> Result<Value> {
    let cwd = follow_cwd(cwd)?;
    let mut body = text.to_owned();
    if let Some(file) = file {
        body.push('\n');
        body.push_str(&std::fs::read_to_string(file)?);
    }
    ensure!(
        !body.trim().is_empty() && body.len() <= 1024 * 1024,
        "follow text must contain 1..1048576 bytes"
    );
    let mut log = Log::new(super::roster::path()?).lock()?;
    let roster = log.read()?;
    let record = roster.tasks.get(id).context("unknown task")?;
    ensure!(
        !record.task.judge,
        "judge tasks require a fresh conversation; follow is refused"
    );
    ensure!(
        record.pending_follow.is_none(),
        "task already has one queued follow"
    );
    ensure!(
        storage::busy(record)?,
        "--queue requires a running turn; use follow for an ended turn"
    );
    log.append(&Event::QueuedFollow(super::ledger::QueuedFollow {
        t: now(),
        task: id.into(),
        body,
        cwd,
    }))?;
    Ok(json!({"id":id,"queued":true}))
}
pub(super) fn dispatch_pending(id: &str, herdr: bool) -> Result<bool> {
    let record = storage::record(id)?;
    if let Some(queued) = &record.pending_follow {
        if let Err(error) = launch_follow(
            &record,
            &queued.body,
            None,
            queued.cwd.as_deref(),
            herdr,
            true,
        ) {
            storage::append(&[Event::FollowError(super::ledger::FollowError {
                t: now(),
                task: id.into(),
                reason: format!("queued follow could not start: {error:#}"),
            })])?;
            return Ok(false);
        }
        return Ok(true);
    }
    Ok(false)
}
pub fn cancel(id: &str) -> Result<Value> {
    let record = storage::record(id)?;
    let turn = record.turn().context("task has no turn")?;
    ensure!(
        turn.ended.is_none() && storage::busy(&record)?,
        "task has no running turn"
    );
    let folder = storage::directory(id, turn.attempt, turn.n)?;
    match storage::write_new(&folder.join("cancel"), b"cancel\n") {
        Ok(()) => {}
        Err(error) if folder.join("cancel").exists() => {
            let _ = error;
        }
        Err(error) => return Err(error),
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let record = storage::record(id)?;
        if record.turn().is_some_and(|t| t.ended.is_some()) {
            return Ok(json!({"id":id,"terminal":record.turn().and_then(|t|t.terminal)}));
        }
        ensure!(
            Instant::now() < deadline,
            "cancellation requested; runner has not recorded its terminal row yet"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}
pub fn close(
    id: &str,
    outcome: Outcome,
    checked: &str,
    do_cancel: bool,
    herdr: bool,
    adopted: Option<&str>,
) -> Result<Value> {
    ensure!(
        !checked.trim().is_empty(),
        "--checked must name what was verified"
    );
    ensure!(
        adopted.is_none_or(|r| !r.trim().is_empty() && !r.chars().any(char::is_control)),
        "adopted reference must not be empty or contain control characters"
    );
    if storage::busy(&storage::record(id)?)? {
        ensure!(do_cancel, "task is running; close requires --cancel");
        cancel(id)?;
    }
    let _guard = storage::turn_lock(id, false)?.context("task has a running turn")?;
    let record = storage::record(id)?;
    ensure!(!storage::busy(&record)?, "task is running");
    let agents = if herdr {
        Sessions::from_env()?.agents()?
    } else {
        vec![]
    };
    storage::append(&[Event::Verdict(Verdict {
        t: now(),
        task: id.into(),
        outcome,
        checked: checked.into(),
        adopted: adopted.map(str::to_owned),
        by: actor::caller(&agents)?,
    })])?;
    Ok(json!({"id":id,"outcome":outcome,"checked":checked,"adopted":adopted}))
}
