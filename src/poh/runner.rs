use super::{
    harness::{self, Stream},
    ledger::{
        Forced, ForcedBy, Loop, Phase, PhaseChange, Quiet, Report, ResultStatus, Run, Terminal,
        Turn,
    },
    now,
    process::{ChildTree, Tree},
    roster::Event,
    storage,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::unix::{fs::OpenOptionsExt, process::CommandExt},
    path::Path,
    process::Stdio,
    sync::mpsc,
    time::{Duration, Instant},
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WorkerResult {
    task: String,
    attempt: u32,
    n: u32,
    status: ResultStatus,
    summary: String,
    paths: Vec<std::path::PathBuf>,
    question: Option<String>,
}
fn result(path: &Path, id: &str, attempt: u32, n: u32) -> Result<Report> {
    let meta = std::fs::symlink_metadata(path).context("result.json missing")?;
    ensure!(
        meta.is_file() && meta.len() <= 1024 * 1024,
        "result.json must be a regular file under 1 MiB"
    );
    let output: WorkerResult = serde_json::from_slice(&std::fs::read(path)?)?;
    validate(output, id, attempt, n)
}
fn validate(output: WorkerResult, id: &str, attempt: u32, n: u32) -> Result<Report> {
    ensure!(
        output.task == id && output.attempt == attempt && output.n == n,
        "result belongs to a different task, attempt or turn"
    );
    ensure!(
        output.status != ResultStatus::EndedWithoutResult,
        "ended_without_result is a runner status"
    );
    ensure!(!output.summary.trim().is_empty(), "result summary is empty");
    ensure!(
        output.status != ResultStatus::NeedsInput
            || output
                .question
                .as_ref()
                .is_some_and(|q| !q.trim().is_empty()),
        "needs_input requires a question"
    );
    for path in &output.paths {
        ensure!(
            path.is_absolute() && path.exists(),
            "result path does not exist or is not absolute: {}",
            path.display()
        );
    }
    Ok(Report {
        t: now(),
        task: output.task,
        attempt,
        n,
        status: output.status,
        summary: output.summary,
        paths: output.paths,
        question: output.question,
    })
}
pub fn write_result(path: &Path, value: serde_json::Value) -> Result<Report> {
    let output: WorkerResult = serde_json::from_value(value)?;
    uuid::Uuid::parse_str(&output.task).context("task must be a UUID")?;
    ensure!(
        output.attempt > 0 && output.n > 0,
        "attempt and turn must be positive"
    );
    let bytes = serde_json::to_vec_pretty(&output)?;
    ensure!(bytes.len() <= 1024 * 1024, "result must be under 1 MiB");
    let id = output.task.clone();
    let (attempt, n) = (output.attempt, output.n);
    let report = validate(output, &id, attempt, n)?;
    let temporary = path.with_file_name(format!(".result-{}.tmp", uuid::Uuid::new_v4()));
    storage::write_new(&temporary, &bytes)?;
    std::fs::rename(&temporary, path)?;
    Ok(report)
}
fn observe_loop(
    run: &Run,
    turn: &Turn,
    stream: &Stream,
    watch: &mut super::signals::LoopWatch,
    start: Instant,
) -> Result<()> {
    if let Some(since) = watch.observe(stream.activity, start.elapsed()) {
        storage::append(&[Event::Loop(Loop {
            t: now(),
            task: run.task.clone(),
            attempt: run.attempt,
            n: turn.n,
            since: turn.started.saturating_add(since.as_secs()),
            compactions: run.loop_after,
        })])?;
        if let Err(error) =
            super::tasks::reconcile(std::env::var("PCTL_RUNTIME").as_deref() == Ok("herdr"))
        {
            eprintln!("loop notice reconcile: {error:#}");
        }
    }
    Ok(())
}
fn startup_summary(folder: &Path, fallback: &str) -> String {
    let mut bytes = Vec::new();
    if let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(folder.join("stderr"))
        && file.metadata().is_ok_and(|meta| meta.is_file())
    {
        let _ = file.take(64 * 1024).read_to_end(&mut bytes);
    }
    let mut summary = crate::conversation::mask(&String::from_utf8_lossy(&bytes));
    if summary.trim().is_empty() {
        summary = if fallback.trim().is_empty() {
            "harness failed before its first stream event".into()
        } else {
            crate::conversation::mask(fallback)
        };
    }
    let mut end = summary.len().min(2000);
    while !summary.is_char_boundary(end) {
        end -= 1;
    }
    summary.truncate(end);
    summary
}
pub fn run(id: &str, attempt: u32) -> Result<()> {
    if let Err(error) = run_turn(id, attempt) {
        let recovery = fail_unfinished(id, attempt, &format!("runner error: {error:#}"));
        return match recovery {
            Ok(()) => Err(error),
            Err(record_error) => {
                Err(error.context(format!("could not record runner failure: {record_error:#}")))
            }
        };
    }
    Ok(())
}
fn fail_unfinished(id: &str, attempt: u32, reason: &str) -> Result<()> {
    let mut log = super::roster::Log::new(super::roster::path()?).lock()?;
    let roster = log.read()?;
    let Some(record) = roster.tasks.get(id) else {
        return Ok(());
    };
    let Some(run) = record
        .run()
        .filter(|r| r.attempt == attempt && r.runner_pid == std::process::id())
    else {
        return Ok(());
    };
    let Some(mut turn) = record
        .turn()
        .filter(|t| t.attempt == attempt && t.ended.is_none())
        .cloned()
    else {
        return Ok(());
    };
    let folder = storage::directory(id, attempt, turn.n)?;
    turn.t = now();
    turn.ended = Some(now());
    turn.terminal = Some(Terminal::Failed);
    let report = Report {
        t: now(),
        task: id.into(),
        attempt,
        n: turn.n,
        status: ResultStatus::Failed,
        summary: startup_summary(&folder, reason),
        paths: vec![],
        question: None,
    };
    let usage = super::ledger::Usage {
        t: now(),
        task: id.into(),
        attempt,
        n: turn.n,
        host: hostname().unwrap_or_else(|_| "unknown".into()),
        harness: run.harness.clone(),
        model_requested: run.model.clone(),
        effort: run.effort.clone(),
        wall_s: now().saturating_sub(turn.started) as f64,
        conversation: turn.conversation.clone(),
        ..super::ledger::Usage::default()
    };
    log.append_many(&[
        Event::Turn(turn),
        Event::Result(report),
        Event::Usage(usage),
    ])?;
    drop(log);
    super::tasks::reconcile(std::env::var("PCTL_RUNTIME").as_deref() == Ok("herdr"))
}
fn run_turn(id: &str, attempt: u32) -> Result<()> {
    let admitted = Instant::now() + Duration::from_secs(15);
    let initial = loop {
        if let Ok(record) = storage::record(id)
            && record
                .run()
                .is_some_and(|r| r.runner_pid == std::process::id())
        {
            break record;
        }
        ensure!(
            Instant::now() < admitted,
            "parent did not commit this runner"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let turn = initial.turn().context("task has no turn")?;
    ensure!(turn.attempt == attempt, "attempt is not current");
    let folder = storage::directory(id, attempt, turn.n)?;
    let deadline = Instant::now() + Duration::from_secs(15);
    while !folder.join("launch").try_exists()? {
        ensure!(
            Instant::now() < deadline,
            "parent did not commit the launch"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let _lock = storage::turn_lock(id, true)?.context("turn lock")?;
    let record = storage::record(id)?;
    let mut run = record.run().context("task has no run")?.clone();
    if let Some(cwd) = record.turn().and_then(|t| t.cwd.as_ref()) {
        run.cwd = cwd.clone();
    }
    let mut task = record.task.clone();
    if task.project_root.is_none() {
        task.project_root = Some(
            super::roster::Log::new(super::roster::path()?)
                .read()?
                .projects
                .get(&task.project)
                .cloned()
                .unwrap_or_else(|| run.cwd.clone()),
        );
    }

    let mut turn = record.turn().context("task has no turn")?.clone();
    ensure!(
        turn.ended.is_none() && run.runner_pid == std::process::id(),
        "runner no longer owns this turn"
    );
    let start = Instant::now();
    let mut stream = Stream {
        conversation: turn.conversation.clone(),
        ..Stream::default()
    };
    let mut loop_watch =
        super::signals::LoopWatch::new(run.loop_after, Duration::from_secs(run.loop_window_s));
    let mut seen_event = false;
    let mut stopped = None;
    let executed = (|| -> Result<(Terminal, Option<i32>)> {
        let mut waited = false;
        let _named = if let Some(name) = &record.task.lock {
            loop {
                if folder.join("cancel").try_exists()? {
                    return Ok((Terminal::Cancelled, None));
                }
                if start.elapsed() >= Duration::from_secs(run.timeout_s) {
                    return Ok((Terminal::Timeout, None));
                }
                let roster = super::roster::Log::new(super::roster::path()?).read()?;
                let older = super::locks::holder(&roster, &record.task.project, name, id)
                    .is_some_and(|r| r.task.lock_order < record.task.lock_order);
                if !older && let Some(lock) = super::locks::acquire(&record.task.project, name)? {
                    break Some(lock);
                }
                if !waited {
                    storage::append(&[Event::Phase(PhaseChange {
                        t: now(),
                        task: id.into(),
                        attempt,
                        n: turn.n,
                        phase: Phase::WaitingLock { name: name.clone() },
                    })])?;
                    waited = true;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        } else {
            None
        };
        if waited {
            storage::append(&[Event::Phase(PhaseChange {
                t: now(),
                task: id.into(),
                attempt,
                n: turn.n,
                phase: Phase::Active,
            })])?;
            if let Err(error) =
                super::tasks::reconcile(std::env::var("PCTL_RUNTIME").as_deref() == Ok("herdr"))
            {
                eprintln!("lock start notice: {error:#}");
            }
        }
        let harness = harness::get(&run.harness)?;
        harness.prepare_state()?;
        let prompt = std::fs::read_to_string(folder.join("brief"))?;
        let argv = harness.argv(&run, &task, &folder, &prompt, turn.conversation.as_deref())?;
        storage::write_new(
            &folder.join("argv.json"),
            &serde_json::to_vec_pretty(&argv)?,
        )?;
        let profile = super::access::profile(
            harness,
            record.task.access,
            &run.cwd,
            &folder,
            &record.task.writable,
            &record.task.deny_read,
            super::access::ControlScope {
                root: task.project_root.as_deref().unwrap_or(&run.cwd),
                writable: &task.writable_control,
            },
        )?;
        let profile_path = folder.join("profile.sb");
        if let Some(profile) = &profile {
            storage::write_new(&profile_path, profile.as_bytes())?;
        } else if harness.boundary == harness::Boundary::Native {
            storage::write_new(
                &folder.join("profile.native.json"),
                &serde_json::to_vec_pretty(
                    &serde_json::json!({"boundary":harness.boundary,"argv":argv}),
                )?,
            )?;
        }

        // The door every start goes through: the conversation this turn writes to is claimed and
        // refused, naming the holder, when a live session, run or process already has it. The claim
        // is held until the harness runs (its argv then names the conversation to every check).
        let range = 1..argv.len();
        let admitted = super::claim::admit(
            super::claim::On::Headless {
                herdr: std::env::var("PCTL_RUNTIME").as_deref() == Ok("herdr"),
            },
            &run.harness,
            argv,
            range,
            turn.conversation.as_deref(),
            &mut Default::default(),
        )?;
        let mut command =
            super::access::command(&admitted, profile.as_ref().map(|_| profile_path.as_path()))?;
        command
            .current_dir(&run.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(File::create(folder.join("stderr"))?)
            .process_group(0)
            .env("PCTL_RUN", format!("{id}/{attempt}"))
            .env("PCTL_BIN", std::env::current_exe()?);
        for key in [
            "HERDR_PANE_ID",
            "PCTL_AGENT_ID",
            "PCTL_RUN_ID",
            "PCTL_PROJECT_ID",
            "PCTL_EVENT_FILE",
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "CODEX_THREAD_ID",
            "HERDR_ENV",
            "HERDR_WORKSPACE_ID",
            "HERDR_TAB_ID",
        ] {
            command.env_remove(key);
        }
        for (key, value) in harness.environment(record.task.net, &folder) {
            command.env(key, value);
        }
        let launched = Instant::now();
        super::process::subreaper()?;
        let child = command
            .spawn()
            .with_context(|| format!("launch headless harness in {}", run.cwd.display()))?;
        let mut owned = ChildTree {
            child,
            tree: Tree::default(),
        };
        let child = &mut owned.child;
        let pid = child.id();
        storage::write_new(&folder.join("harness.pid"), pid.to_string().as_bytes())?;
        drop(admitted);
        let tree = &mut owned.tree;
        tree.observe(pid)?;
        let stdout = child.stdout.take().context("harness stdout")?;
        let raw = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(folder.join("stream.jsonl"))?;
        let (tx, rx) = mpsc::sync_channel(256);
        let reader = std::thread::spawn(move || -> Result<()> {
            let mut raw = raw;
            let mut reader = BufReader::new(stdout);
            let mut bytes = Vec::new();
            while reader.read_until(b'\n', &mut bytes)? > 0 {
                raw.write_all(&bytes)?;
                raw.flush()?;
                let value = serde_json::from_slice(&bytes).ok();
                if tx.send(value).is_err() {
                    break;
                }
                bytes.clear();
            }
            raw.sync_all()?;
            Ok(())
        });
        let mut forced = None;
        let mut last_event = Instant::now();
        let mut last_cpu = Instant::now();
        let mut phase = waited.then_some(Phase::Active);
        let mut since = now();

        let status = loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Some(value)) => {
                    seen_event = true;
                    harness.consume(&value, &mut stream);
                    observe_loop(&run, &turn, &stream, &mut loop_watch, start)?;
                    last_event = Instant::now();
                    since = now();

                    // The cache is for board rendering only; native events remain authoritative.
                    storage::replace(&folder.join("progress"), stream.progress.as_bytes())?;
                    storage::replace(&folder.join("last-event"), since.to_string().as_bytes())?;
                }
                Ok(None)
                | Err(mpsc::RecvTimeoutError::Timeout)
                | Err(mpsc::RecvTimeoutError::Disconnected) => {}
            }
            if folder.join("cancel").try_exists()? {
                forced = Some(Terminal::Cancelled);
                stopped = Some((ForcedBy::Cancel, start.elapsed()));
            }
            if start.elapsed() >= Duration::from_secs(run.timeout_s) {
                forced = Some(Terminal::Timeout);
                stopped = Some((ForcedBy::Timeout, start.elapsed()));
            }
            if forced.is_none()
                && !seen_event
                && launched.elapsed() >= Duration::from_secs(run.start_timeout_s)
            {
                if let Ok(Some(value)) = rx.try_recv() {
                    seen_event = true;
                    harness.consume(&value, &mut stream);
                    observe_loop(&run, &turn, &stream, &mut loop_watch, start)?;
                    last_event = Instant::now();
                } else {
                    forced = Some(Terminal::Failed);
                    stopped = Some((ForcedBy::StartDeadline, launched.elapsed()));
                }
            }
            if forced.is_some() {
                tree.stop(pid)?;
                break child.wait()?;
            }
            tree.observe(pid)?;
            if tree.active() {
                last_cpu = Instant::now();
            }
            if let Some(status) = child.try_wait()? {
                break status;
            }
            let quiet_due = run.quiet_after_s > 0
                && last_cpu.elapsed() >= Duration::from_secs(run.quiet_after_s)
                && last_event.elapsed() >= Duration::from_secs(run.quiet_after_s);
            let observed = super::signals::phase(&stream, tree.waiting_heavy(), quiet_due);
            if phase.as_ref() != Some(&observed) {
                let mut events = vec![Event::Phase(PhaseChange {
                    t: now(),
                    task: id.into(),
                    attempt,
                    n: turn.n,
                    phase: observed.clone(),
                })];
                if observed == Phase::Quiet {
                    events.push(Event::Quiet(Quiet {
                        t: now(),
                        task: id.into(),
                        attempt,
                        n: turn.n,
                        since: since.max(now().saturating_sub(last_cpu.elapsed().as_secs())),
                        last_progress: stream.progress.clone(),
                    }));
                }
                storage::append(&events)?;
                if observed == Phase::Quiet
                    && let Err(error) = super::tasks::reconcile(
                        std::env::var("PCTL_RUNTIME").as_deref() == Ok("herdr"),
                    )
                {
                    eprintln!("quiet notice reconcile: {error:#}");
                }
                phase = Some(observed);
            }
        };
        tree.stop(pid)?;
        // Escaped descendants can keep stdout open after the harness dies. Bound the whole drain.
        let drain_until = Instant::now() + Duration::from_secs(2);
        while let Some(left) = drain_until.checked_duration_since(Instant::now()) {
            let Ok(value) = rx.recv_timeout(left) else {
                break;
            };
            if let Some(value) = value {
                seen_event = true;
                harness.consume(&value, &mut stream);
                observe_loop(&run, &turn, &stream, &mut loop_watch, start)?;
            }
        }
        drop(rx);
        while !reader.is_finished() && Instant::now() < drain_until {
            std::thread::sleep(Duration::from_millis(5));
        }
        if reader.is_finished() {
            reader
                .join()
                .map_err(|_| anyhow::anyhow!("stream reader panicked"))??;
        }
        let terminal = forced.unwrap_or_else(|| {
            if status.code().is_none() {
                Terminal::Lost
            } else if stream.terminal == Some(Terminal::Limited) {
                Terminal::Limited
            } else if !status.success() {
                Terminal::Failed
            } else {
                stream.terminal.unwrap_or(Terminal::Failed)
            }
        });
        Ok((terminal, status.code()))
    })();
    let (terminal, exit) = match executed {
        Ok(out) => out,
        Err(error) => {
            stream.summary = format!("runner error: {error:#}");
            (Terminal::Failed, None)
        }
    };
    turn.t = now();
    turn.ended = Some(now());
    turn.exit = exit;
    turn.terminal = Some(terminal);
    turn.start_failed = terminal == Terminal::Failed && !seen_event;
    turn.forced = stopped.map(|(by, after)| Forced {
        by,
        after_ms: after.as_millis().try_into().unwrap_or(u64::MAX),
    });
    turn.conversation = stream.conversation.clone();
    turn.retry_after = stream.retry;
    let mut usage = stream.usage;
    usage.t = now();
    usage.task = id.into();
    usage.attempt = attempt;
    usage.n = turn.n;
    usage.host = hostname()?;
    usage.harness = run.harness.clone();
    usage.model_requested = run.model.clone();
    usage.effort = run.effort.clone();
    usage.wall_s = start.elapsed().as_secs_f64();
    usage.conversation = stream.conversation;
    let mut events = vec![Event::Turn(turn.clone()), Event::Usage(usage)];
    if terminal == Terminal::Limited
        && storage::record(id)?
            .phases
            .last()
            .is_none_or(|p| !matches!(p.phase, Phase::Limited { .. }) || p.n != turn.n)
    {
        events.push(Event::Phase(PhaseChange {
            t: now(),
            task: id.into(),
            attempt,
            n: turn.n,
            phase: Phase::Limited {
                until: stream.until.clone().or_else(|| turn.retry_after.clone()),
            },
        }));
    }
    if matches!(terminal, Terminal::Ok | Terminal::Failed) {
        let report = if terminal == Terminal::Ok {
            result(&folder.join("result.json"), id, attempt, turn.n)
        } else {
            Err(anyhow::anyhow!("harness did not end successfully"))
        };
        events.push(Event::Result(report.unwrap_or_else(|error| Report {
            t: now(),
            task: id.into(),
            attempt,
            n: turn.n,
            status: if turn.start_failed {
                ResultStatus::Failed
            } else {
                ResultStatus::EndedWithoutResult
            },
            summary: if turn.start_failed {
                startup_summary(&folder, &stream.summary)
            } else {
                format!("{}\n{error:#}", stream.summary)
                    .trim()
                    .chars()
                    .take(8000)
                    .collect()
            },
            paths: vec![folder.join("stream.jsonl"), folder.join("stderr")],
            question: None,
        })));
    }
    storage::append(&events)?;
    super::tasks::dispatch_pending(id, std::env::var("PCTL_RUNTIME").as_deref() == Ok("herdr"))?;
    drop(_lock);
    super::tasks::reconcile(std::env::var("PCTL_RUNTIME").as_deref() == Ok("herdr"))?;
    Ok(())
}
pub fn hostname() -> Result<String> {
    let mut bytes = [0u8; 256];
    // SAFETY: the writable buffer is sized explicitly and never read beyond its length.
    ensure!(
        unsafe { libc::gethostname(bytes.as_mut_ptr().cast(), bytes.len()) } == 0,
        "hostname failed"
    );
    Ok(String::from_utf8_lossy(bytes.split(|b| *b == 0).next().unwrap_or_default()).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_summary_does_not_follow_a_worker_replaced_stderr_link() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("run");
        std::fs::create_dir(&folder).unwrap();
        let target = root.path().join("other-file");
        std::fs::write(&target, "UNLABELED_SYNTHETIC_CANARY").unwrap();
        std::os::unix::fs::symlink(&target, folder.join("stderr")).unwrap();
        assert_eq!(
            startup_summary(&folder, "failed to start"),
            "failed to start"
        );
    }
}
