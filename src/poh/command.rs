use super::{
    board,
    ledger::{Access, Executor},
    roster::Outcome,
    runner, tasks,
};
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use std::{
    io::{IsTerminal, Write},
    path::PathBuf,
};

struct WatchTerminal;
impl WatchTerminal {
    fn enter() -> Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        let guard = Self;
        crossterm::execute!(
            std::io::stdout(),
            crossterm::terminal::EnterAlternateScreen,
            crossterm::cursor::Hide
        )?;
        Ok(guard)
    }
}
impl Drop for WatchTerminal {
    fn drop(&mut self) {
        let _ = crossterm::execute!(
            std::io::stdout(),
            crossterm::cursor::Show,
            crossterm::terminal::LeaveAlternateScreen
        );
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

#[derive(Subcommand)]
#[allow(
    clippy::large_enum_variant,
    reason = "One-shot CLI parsing keeps the start options together."
)]
pub enum Command {
    /// Ledger counts per unit and in total.
    Stats {
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        unit_prefix: Option<String>,
        /// Units first started on or after this UTC date (YYYY-MM-DD).
        #[arg(long, value_parser=super::stats::date)]
        since: Option<u64>,
        #[arg(long)]
        json: bool,
    },
    /// Safely reclaim a closed task's managed worktree.
    Worktree {
        #[command(subcommand)]
        command: WorktreeCommand,
    },
    /// Internal worker result writer; validates before replacing the result file.
    #[command(hide = true)]
    Report {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        task: String,
        #[arg(long)]
        attempt: u32,
        #[arg(long)]
        turn: u32,
        #[arg(long,value_parser=["done","needs_input","failed"])]
        status: String,
        #[arg(long)]
        summary: String,
        #[arg(long = "path")]
        paths: Vec<PathBuf>,
        #[arg(long)]
        question: Option<String>,
    },
    /// Start one detached headless task; return its id immediately.
    Start {
        #[arg(long)]
        brief: PathBuf,
        #[arg(long)]
        worker: String,
        #[arg(long, value_enum)]
        access: Option<Access>,
        #[arg(long)]
        net: bool,
        /// Extra writable path; absolute, existing, outside harness and credential state.
        #[arg(long)]
        writable: Vec<PathBuf>,
        /// Explicit exception for one listed project-root control file or directory.
        #[arg(long)]
        writable_control: Vec<PathBuf>,
        #[arg(long)]
        deny_read: Vec<PathBuf>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        lock: Option<String>,
        #[arg(long, requires = "lock")]
        lock_wait: bool,
        #[arg(long, conflicts_with = "worktree")]
        cwd: Option<PathBuf>,
        /// Deliberate root for a project not yet in the ledger.
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// From project HEAD: pctl/task/NAME at <project>-wt-NAME beside the project; refuses dirty base, existing path/branch, invalid name.
        #[arg(long)]
        worktree: Option<String>,
        /// One-line board goal (100 characters); defaults to the brief heading, then --why.
        #[arg(long)]
        goal: Option<String>,
        #[arg(long, default_value = "")]
        why: String,
        #[arg(long,default_value="4h",value_parser=duration)]
        timeout: u64,
        /// Fail and stop the process tree if no stream event arrives in this window.
        #[arg(long,default_value="120s",value_parser=duration)]
        start_timeout: u64,
        /// Notify after this much stream and CPU inactivity with no in-flight tools; 0 disables.
        #[arg(long,default_value="15m",value_parser=quiet_duration)]
        quiet_after: u64,
        /// Compactions without tool use before one loop notice; 0 disables.
        #[arg(long, default_value_t = 3)]
        loop_after: u32,
        #[arg(long, default_value="20m", value_parser=duration)]
        loop_window: u64,
        #[arg(long, value_enum, default_value = "headless")]
        executor: Executor,
        #[arg(long)]
        unit: Option<String>,
        #[arg(long)]
        parent: Option<String>,
        #[arg(long)]
        judge: bool,
    },
    /// Resume this task's native conversation; refuse overlapping turns.
    Follow {
        id: String,
        #[arg(required_unless_present = "file")]
        text: Option<String>,
        #[arg(long)]
        queue: bool,
        #[arg(long)]
        file: Option<PathBuf>,
        /// Continue in this existing directory; record it on the next turn.
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Board of work derived from the ledger and runner processes.
    List {
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        watch: bool,
        #[arg(long)]
        unit: Option<String>,
        #[arg(long)]
        tree: bool,
        #[arg(long, conflicts_with = "json")]
        markdown: bool,
    },
    /// Every task record, checked verdict, and run file path.
    Get { id: String },
    /// Tail of the native event stream as readable lines.
    Log {
        id: String,
        #[arg(long, default_value = "40")]
        lines: usize,
    },
    /// Read the stream, or take the conversation's writer lock on a screen.
    Open {
        id: String,
        #[arg(long)]
        take: bool,
    },
    /// Cancel the complete process tree of the running turn.
    Cancel { id: String },
    /// Record a main's outcome and the evidence it checked.
    Close {
        id: String,
        #[arg(long,value_parser=["accepted","reworked","escalated","abandoned"])]
        outcome: String,
        #[arg(long)]
        checked: String,
        #[arg(long)]
        adopted: Option<String>,
        #[arg(long)]
        cancel: bool,
    },
    /// Internal detached runner entry point.
    #[command(hide = true)]
    Run { id: String, attempt: u32 },
}
#[derive(Subcommand)]
pub enum WorktreeCommand {
    Reclaim { id: String },
}
fn seconds(text: &str) -> Option<u64> {
    let (number, multiplier) = match text.as_bytes().last() {
        Some(b's') => (&text[..text.len() - 1], 1),
        Some(b'm') => (&text[..text.len() - 1], 60),
        Some(b'h') => (&text[..text.len() - 1], 3600),
        _ => (text, 1),
    };
    number
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(multiplier))
        .filter(|n| *n <= 604800)
}
fn duration(text: &str) -> std::result::Result<u64, String> {
    seconds(text).filter(|n| *n > 0).ok_or_else(|| {
        "timeout must be positive seconds, minutes (m), or hours (h), at most 7 days".into()
    })
}
fn quiet_duration(text: &str) -> std::result::Result<u64, String> {
    seconds(text).ok_or_else(|| {
        "quiet-after must be seconds, minutes (m), or hours (h), at most 7 days; 0 disables".into()
    })
}

pub fn execute(command: &Command, herdr: bool) -> Result<()> {
    if let Command::Run { id, attempt } = command {
        return runner::run(id, *attempt);
    }
    if let Command::Report {
        file,
        task,
        attempt,
        turn,
        status,
        summary,
        paths,
        question,
    } = command
    {
        let report = runner::write_result(
            file,
            serde_json::json!({"task":task,"attempt":attempt,"n":turn,"status":status,"summary":summary,"paths":paths,"question":question}),
        )?;
        println!("{}", serde_json::to_string(&report)?);
        return Ok(());
    }
    // Refuse overlap immediately, then give every verb the same reconciliation boundary.
    if let Command::Follow {
        id, queue: false, ..
    } = command
    {
        let id = super::storage::resolve(id)?;
        let _guard = super::storage::turn_lock(&id, false)?
            .context("task has a running turn; follow was refused, not queued")?;
        ensure!(
            !super::storage::busy(&super::storage::record(&id)?)?,
            "task has a running turn; follow was refused, not queued"
        );
    }
    if !matches!(
        command,
        Command::Start { dry_run: true, .. } | Command::Stats { .. }
    ) {
        tasks::reconcile(herdr)?;
    }
    let value = match command {
        Command::Stats {
            project,
            unit_prefix,
            since,
            json,
        } => {
            let card = super::stats::read(project.as_deref(), unit_prefix.as_deref(), *since)?;
            if *json {
                println!("{}", serde_json::to_string(&card)?);
            } else {
                print!("{}", super::stats::table(&card));
            }
            return Ok(());
        }
        Command::Worktree {
            command: WorktreeCommand::Reclaim { id },
        } => super::worktrees::reclaim(&super::storage::resolve(id)?)?,
        Command::Start {
            brief,
            worker,
            access,
            net,
            writable,
            writable_control,
            deny_read,
            dry_run,
            lock,
            lock_wait,
            cwd,
            project_root,
            worktree,
            goal,
            why,
            timeout,
            start_timeout,
            quiet_after,
            loop_after,
            loop_window,
            executor,
            unit,
            parent,
            judge,
        } => tasks::start(
            tasks::Start {
                brief,
                worker,
                access: *access,
                deny_read,
                dry_run: *dry_run,
                lock: lock.as_deref(),
                lock_wait: *lock_wait,
                net: *net,
                writable,
                writable_control,
                cwd: cwd.as_deref(),
                project_root: project_root.as_deref(),
                worktree: worktree.as_deref(),
                goal: goal.as_deref(),
                why,
                timeout_s: *timeout,
                start_timeout_s: *start_timeout,
                quiet_after_s: *quiet_after,
                loop_after: *loop_after,
                loop_window_s: *loop_window,
                executor: *executor,
                unit: unit.as_deref(),
                parent: parent.as_deref(),
                judge: *judge,
            },
            herdr,
        )?,
        Command::Follow {
            id,
            text,
            file,
            queue,
            cwd,
        } => {
            if *queue {
                tasks::queue(
                    &super::storage::resolve(id)?,
                    text.as_deref().unwrap_or_default(),
                    file.as_deref(),
                    cwd.as_deref(),
                )?
            } else {
                tasks::follow(
                    &super::storage::resolve(id)?,
                    text.as_deref().unwrap_or_default(),
                    file.as_deref(),
                    cwd.as_deref(),
                    herdr,
                )?
            }
        }
        Command::List {
            project,
            all,
            json,
            watch,
            unit,
            tree,
            markdown,
        } => {
            ensure!(
                !watch || std::io::stdout().is_terminal(),
                "--watch requires a terminal"
            );
            let _terminal = watch.then(WatchTerminal::enter).transpose()?;
            loop {
                tasks::reconcile(herdr)?;
                let rows = board::select(
                    board::list(project.as_deref(), *all || *tree || unit.is_some())?,
                    unit.as_deref(),
                    *tree,
                );
                if *watch {
                    print!("\x1b[2J\x1b[H");
                }
                if *json {
                    print!(
                        "{}{}",
                        serde_json::to_string(&rows)?,
                        if *watch { "\r\n" } else { "\n" }
                    );
                } else {
                    let text = if *markdown {
                        board::markdown(&rows)
                    } else {
                        board::render(&rows)
                    };
                    print!(
                        "{}",
                        if *watch {
                            text.replace('\n', "\r\n")
                        } else {
                            text
                        }
                    );
                }
                std::io::stdout().flush()?;
                if !watch {
                    break;
                }
                if crossterm::event::poll(std::time::Duration::from_secs(1))?
                    && let crossterm::event::Event::Key(key) = crossterm::event::read()?
                    && (matches!(
                        key.code,
                        crossterm::event::KeyCode::Char('q') | crossterm::event::KeyCode::Esc
                    ) || (key.code == crossterm::event::KeyCode::Char('c')
                        && key
                            .modifiers
                            .contains(crossterm::event::KeyModifiers::CONTROL)))
                {
                    break;
                }
            }
            return Ok(());
        }
        Command::Get { id } => board::get(&super::storage::resolve(id)?)?,
        Command::Log { id, lines } => {
            for line in board::log(&super::storage::resolve(id)?, *lines)? {
                println!("{line}");
            }
            return Ok(());
        }
        Command::Cancel { id } => tasks::cancel(&super::storage::resolve(id)?)?,
        Command::Close {
            id,
            outcome,
            checked,
            adopted,
            cancel,
        } => {
            let outcome: Outcome =
                serde_json::from_value(serde_json::Value::String(outcome.clone()))
                    .context("invalid outcome")?;
            tasks::close(
                &super::storage::resolve(id)?,
                outcome,
                checked,
                *cancel,
                herdr,
                adopted.as_deref(),
            )?
        }
        Command::Open { id, take } => {
            let id = super::storage::resolve(id)?;
            if *take {
                super::open::take(&id)?;
            } else {
                super::open::read(&id)?;
            }
            return Ok(());
        }
        Command::Run { .. } | Command::Report { .. } => {
            unreachable!()
        }
    };
    println!("{}", serde_json::to_string(&value)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_threshold_accepts_disabled_and_bounded_durations() {
        for (text, expected) in [
            ("0", 0),
            ("0s", 0),
            ("1s", 1),
            ("15m", 900),
            ("168h", 604800),
        ] {
            assert_eq!(quiet_duration(text), Ok(expected));
        }
        for text in ["-1", "1ms", "169h", "18446744073709551615h", ""] {
            assert!(quiet_duration(text).is_err(), "{text}");
        }
        assert!(duration("0").is_err());
    }
}
