use super::{
    Sessions,
    actor::{self, InboxAction},
    ledger::Told,
    now,
    roster::{self, Event, Log, Roster},
    tasks,
};
use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::{IsTerminal, Write},
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Decide,
    Check,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Ask {
    pub t: u64,
    pub id: String,
    pub project: String,
    pub by: String,
    pub kind: Kind,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applies_to: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Answer {
    pub t: u64,
    pub ask: String,
    pub text: String,
    pub by: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Withdraw {
    pub t: u64,
    pub ask: String,
    pub by: String,
    pub why: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Applied {
    pub t: u64,
    pub ask: String,
    pub by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_gap: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Delegate {
    pub t: u64,
    pub project: String,
    pub name: String,
    pub by: String,
    #[serde(default)]
    pub revoke: bool,
}
#[derive(Clone, Debug)]
pub struct Item {
    pub ask: Ask,
    pub answer: Option<Answer>,
    pub withdraw: Option<Withdraw>,
    pub applied: Option<Applied>,
    pub told: bool,
    pub order: usize,
}
impl Item {
    pub fn open(&self) -> bool {
        self.answer.is_none() && self.withdraw.is_none()
    }
    fn state(&self) -> &'static str {
        if self.applied.is_some() {
            "applied"
        } else if self.answer.is_some() {
            "answered"
        } else if self.withdraw.is_some() {
            "withdrawn"
        } else {
            "open"
        }
    }
}

#[derive(Args, Default)]
pub struct List {
    #[arg(long)]
    project: Option<String>,
    #[arg(long)]
    all: bool,
    #[arg(long, conflicts_with = "watch")]
    json: bool,
    #[arg(long)]
    watch: bool,
}
#[derive(Args)]
pub struct Options {
    #[command(flatten)]
    list: List,
    #[command(subcommand)]
    command: Option<Command>,
}
#[derive(Subcommand)]
enum Command {
    /// File what the person must decide or check.
    Ask {
        #[arg(long, value_enum)]
        kind: Kind,
        text: String,
        #[arg(long, conflicts_with = "link")]
        path: Option<PathBuf>,
        #[arg(long)]
        link: Option<String>,
        #[arg(long)]
        task: Option<String>,
        /// Two to four choices, in display order. Repeat for each choice.
        #[arg(long = "option")]
        options: Vec<String>,
        #[arg(long)]
        recommend: Option<String>,
        /// Task id or result path identifying the revision being discussed.
        #[arg(long)]
        applies_to: Option<String>,
    },
    /// Open items across projects, oldest first.
    List(List),
    /// Answer as the person or their project delegate.
    Answer {
        id: String,
        text: String,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Withdraw your ask, or any ask as the person.
    Withdraw {
        id: String,
        #[arg(long)]
        why: String,
    },
    /// Record that the asker acted on the answer.
    Applied {
        id: String,
        #[arg(long, value_parser = ["yes", "no"])]
        skill_gap: Option<String>,
        #[arg(long)]
        note: Option<String>,
    },
    /// Let an agent answer for the person in one project.
    Delegate {
        name: String,
        #[arg(long)]
        project: String,
        #[arg(long)]
        revoke: bool,
    },
}

pub(super) fn main(roster: &Roster, project: &str) -> Option<String> {
    if let Some(name) = roster.mains.get(project)
        && roster
            .entries
            .get(name)
            .is_some_and(|e| e.project == project && e.closed.is_none())
    {
        return Some(name.clone());
    }
    let mut mains = roster
        .entries
        .values()
        .filter(|e| e.project == project && e.role == "main" && e.closed.is_none());
    let first = mains.next()?;
    mains.next().is_none().then(|| first.name.clone())
}
fn item<'a>(roster: &'a Roster, id: &str) -> Result<&'a Item> {
    if let Some(item) = roster.inbox.get(id) {
        return Ok(item);
    }
    let mut matches = roster.inbox.values().filter(|i| i.ask.id.starts_with(id));
    ensure!(!id.is_empty(), "ask id is empty");
    let item = matches.next().context("unknown ask id")?;
    ensure!(
        matches.next().is_none(),
        "ambiguous ask id; use the full id"
    );
    Ok(item)
}
fn open(item: &Item) -> Result<()> {
    if let Some(withdraw) = &item.withdraw {
        anyhow::bail!("ask {} is withdrawn: {}", item.ask.id, withdraw.why);
    }
    ensure!(
        item.open(),
        "ask {} is already {}",
        item.ask.id,
        item.state()
    );
    Ok(())
}
fn text(text: &str) -> Result<()> {
    ensure!(!text.trim().is_empty(), "text must not be empty");
    Ok(())
}
fn absolute_file(path: &Path) -> Result<PathBuf> {
    ensure!(path.is_absolute(), "path must be absolute");
    ensure!(path.is_file(), "path must exist and be a file");
    std::fs::canonicalize(path).context("path must exist")
}

pub fn execute(options: &Options, herdr: bool) -> Result<()> {
    tasks::reconcile(herdr)?;
    let Some(command) = &options.command else {
        return show(&options.list, herdr, true);
    };
    if let Command::List(list) = command {
        return show(list, herdr, false);
    }
    let value = act(command, herdr)?;
    println!("{}", serde_json::to_string(&value)?);
    Ok(())
}
fn act(command: &Command, herdr: bool) -> Result<Value> {
    let sessions = herdr.then(Sessions::from_env).transpose()?;
    let agents = sessions
        .as_ref()
        .map(Sessions::agents)
        .transpose()?
        .unwrap_or_default();
    let mut log = Log::new(roster::path()?).lock()?;
    let roster = log.read()?;
    let actor = actor::inbox(&roster, sessions.as_ref(), &agents)?;
    let event = match command {
        Command::Ask {
            kind,
            text: question,
            path,
            link,
            task,
            options,
            recommend,
            applies_to,
        } => {
            text(question)?;
            ensure!(
                question.chars().count() <= 2000,
                "ask text must be at most 2000 characters"
            );
            ensure!(
                options.is_empty() || (2..=4).contains(&options.len()),
                "supply 2 to 4 options"
            );
            for value in options
                .iter()
                .chain(recommend.iter())
                .chain(applies_to.iter())
            {
                text(value)?;
            }
            let project = actor
                .project
                .as_deref()
                .context("only a main or run may file an ask")?;
            actor::authorize(&actor, InboxAction::Ask, project, None, &roster)?;
            let path = path.as_deref().map(absolute_file).transpose()?;
            if let Some(link) = link {
                ensure!(
                    (link.starts_with("https://") || link.starts_with("http://"))
                        && !link.chars().any(char::is_whitespace),
                    "link must be an http or https URL"
                );
            }
            if let Some(task) = task {
                ensure!(
                    roster
                        .tasks
                        .get(task)
                        .is_some_and(|t| t.task.project == project),
                    "task must belong to the ask's project"
                );
            }
            Event::Ask(Ask {
                t: now(),
                id: uuid::Uuid::new_v4().to_string(),
                project: project.into(),
                by: actor.name,
                kind: *kind,
                text: question.clone(),
                path,
                link: link.clone(),
                task: task.clone(),
                options: options.clone(),
                recommend: recommend.clone(),
                applies_to: applies_to.clone(),
            })
        }
        Command::Answer {
            id,
            text: answer,
            file,
        } => {
            let item = item(&roster, id)?;
            actor::authorize(
                &actor,
                InboxAction::Answer,
                &item.ask.project,
                Some(&item.ask.by),
                &roster,
            )?;
            open(item)?;
            let mut answer = answer.clone();
            if let Some(file) = file {
                answer.push_str("\n\n");
                answer.push_str(
                    &std::fs::read_to_string(file).context("answer file must be readable UTF-8")?,
                );
            }
            text(&answer)?;
            Event::Answer(Answer {
                t: now(),
                ask: item.ask.id.clone(),
                text: answer,
                by: actor.name,
            })
        }
        Command::Withdraw { id, why } => {
            let item = item(&roster, id)?;
            actor::authorize(
                &actor,
                InboxAction::Withdraw,
                &item.ask.project,
                Some(&item.ask.by),
                &roster,
            )?;
            open(item)?;
            text(why)?;
            Event::Withdraw(Withdraw {
                t: now(),
                ask: item.ask.id.clone(),
                by: actor.name,
                why: why.clone(),
            })
        }
        Command::Applied {
            id,
            skill_gap,
            note,
        } => {
            let item = item(&roster, id)?;
            actor::authorize(
                &actor,
                InboxAction::Applied,
                &item.ask.project,
                Some(&item.ask.by),
                &roster,
            )?;
            ensure!(
                item.applied.is_none(),
                "ask {} is already applied",
                item.ask.id
            );
            ensure!(
                item.answer.is_some(),
                "ask {} needs an answer before it can be applied; current state is {}",
                item.ask.id,
                item.state()
            );
            Event::Applied(Applied {
                t: now(),
                ask: item.ask.id.clone(),
                by: actor.name,
                skill_gap: skill_gap.as_deref().map(|s| s == "yes"),
                note: note.clone(),
            })
        }
        Command::Delegate {
            name,
            project,
            revoke,
        } => {
            actor::authorize(&actor, InboxAction::Delegate, project, None, &roster)?;
            crate::validate_name(project)?;
            ensure!(
                !name.is_empty() && !name.chars().any(char::is_whitespace),
                "agent name must not be empty or contain whitespace"
            );
            Event::Delegate(Delegate {
                t: now(),
                project: project.clone(),
                name: name.clone(),
                by: actor.name,
                revoke: *revoke,
            })
        }
        Command::List(_) => unreachable!(),
    };
    log.append(&event)?;
    drop(log);
    // The committed answer remains pending if the main is absent or guarding its input.
    tasks::reconcile(herdr)?;
    let value = match event {
        Event::Ask(ask) => json!({"id":ask.id}),
        Event::Answer(answer) => serde_json::to_value(answer)?,
        Event::Withdraw(withdraw) => serde_json::to_value(withdraw)?,
        Event::Applied(applied) => serde_json::to_value(applied)?,
        Event::Delegate(delegate) => serde_json::to_value(delegate)?,
        _ => unreachable!(),
    };
    Ok(value)
}

pub fn list(project: Option<&str>, all: bool) -> Result<Vec<Value>> {
    let roster = Log::new(roster::path()?).read()?;
    let mut items: Vec<_> = roster
        .inbox
        .values()
        .filter(|i| (all || i.open()) && project.is_none_or(|p| p == i.ask.project))
        .collect();
    items.sort_by_key(|i| (i.ask.t, i.order));
    items
        .into_iter()
        .map(|i| {
            let mut row = serde_json::to_value(&i.ask)?;
            row["state"] = json!(i.state());
            row["age_s"] = json!(now().saturating_sub(i.ask.t));
            row["answer"] = json!(i.answer);
            row["withdraw"] = json!(i.withdraw);
            row["applied"] = json!(i.applied);
            row["told"] = json!(i.told);
            Ok(row)
        })
        .collect()
}

fn reserve(id: &str) -> Result<bool> {
    let mut log = Log::new(roster::path()?).lock()?;
    let roster = log.read()?;
    let item = item(&roster, id)?;
    if item.told || item.answer.is_none() {
        return Ok(false);
    }
    log.append(&Event::Told(Told {
        t: now(),
        ask: Some(id.into()),
        task: String::new(),
        transition: String::new(),
        n: 0,
    }))?;
    Ok(true)
}
pub(super) fn notify(roster: &Roster, sessions: Option<(&Sessions, &[Value])>) -> Result<()> {
    for item in roster
        .inbox
        .values()
        .filter(|i| i.answer.is_some() && !i.told)
    {
        let answer = item.answer.as_ref().context("answered item")?;
        let folder = roster::path()?
            .parent()
            .context("roster parent")?
            .join("inbox-receipts");
        super::storage::private_dir(&folder)?;
        let path = folder.join(format!("{}-answer.json", item.ask.id));
        super::storage::replace(
            &path,
            &serde_json::to_vec_pretty(&json!({"ask":item.ask,"answer":answer}))?,
        )?;
        let notice = super::notice::build(
            &[super::notice::Item {
                task: &item.ask.id,
                worker: "inbox",
                transition: "answer",
                summary: &answer.text,
            }],
            &path,
        )?;
        let Some(target) = super::projects::main_target(roster, &item.ask.project)? else {
            continue;
        };
        let name = target["name"].as_str().context("main target name")?;
        if let Some((sessions, agents)) = sessions
            && target["runtime"] == "herdr"
        {
            sessions.guarded_notice(roster, agents, name, &notice, || reserve(&item.ask.id))?;
        } else {
            let cwd = Path::new(target["cwd"].as_str().context("main target cwd")?);
            let herdr = target["runtime"] == "herdr";
            if !herdr && !reserve(&item.ask.id)? {
                continue;
            }
            let receipt_path = folder.join(format!("{}.json", item.ask.id));
            if herdr {
                super::notice::deliver(
                    &receipt_path,
                    || tasks::legacy_job(&["msg", name, &notice], Some(("inbox", cwd))),
                    || reserve(&item.ask.id),
                )?;
                continue;
            }
            let receipt = tasks::legacy_job(&["msg", name, &notice], Some(("inbox", cwd)))?;
            // Preserve the transport receipt independently of the append-only decision records.
            let folder = roster::path()?
                .parent()
                .context("roster parent")?
                .join("inbox-receipts");
            std::fs::create_dir_all(&folder)?;
            std::fs::write(receipt_path, serde_json::to_vec(&receipt)?)?;
        }
    }
    Ok(())
}

pub(super) fn reopen_notice(text: &str, evidence: &Path, to: &str) -> Result<bool> {
    let full: Value = serde_json::from_slice(&std::fs::read(evidence)?)?;
    let id = full["ask"]["id"].as_str().context("notice ask id")?;
    let roster = Log::new(roster::path()?).read()?;
    let item = item(&roster, id)?;
    let Some(answer) = &item.answer else {
        return Ok(false);
    };
    if serde_json::to_value(&item.ask)? != full["ask"]
        || serde_json::to_value(answer)? != full["answer"]
    {
        return Ok(true);
    }
    let expected = super::notice::build(
        &[super::notice::Item {
            task: id,
            worker: "inbox",
            transition: "answer",
            summary: &answer.text,
        }],
        evidence,
    )?;
    ensure!(
        expected == text,
        "queued job notice does not match its inbox evidence"
    );
    super::notice::reopen(
        &evidence
            .parent()
            .context("notice folder")?
            .join(format!("{id}.json")),
        "",
        Some(id),
        "",
        to,
    )
}

fn show(options: &List, herdr: bool, default: bool) -> Result<()> {
    if options.watch
        || (default
            && !options.json
            && std::io::stdin().is_terminal()
            && std::io::stdout().is_terminal())
    {
        ensure!(
            std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
            "--watch needs a terminal"
        );
        watch(options, herdr)
    } else {
        let rows = list(options.project.as_deref(), options.all)?;
        if options.json {
            println!("{}", serde_json::to_string(&rows)?);
        } else {
            print!("{}", render(&rows, usize::MAX, None));
        }
        Ok(())
    }
}

fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}
fn clip(text: &str, width: usize) -> String {
    let text = clean(text);
    if unicode_width::UnicodeWidthStr::width(text.as_str()) <= width {
        return text;
    }
    let mut result = String::new();
    let mut used = 0;
    for c in text.chars() {
        let n = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if used + n + 1 > width {
            break;
        }
        result.push(c);
        used += n;
    }
    if width > 0 {
        result.push('…');
    }
    result
}
pub fn render(rows: &[Value], width: usize, selected: Option<usize>) -> String {
    let width = width.saturating_sub(1);
    let mut lines = vec!["PCTL · Inbox".into(), "".into()];
    if rows.is_empty() {
        lines.push("No open items.".into());
    }
    for (index, row) in rows.iter().enumerate() {
        lines.push(clip(
            &format!(
                "{} {}  {}  {}  {}  {}s{}",
                if selected == Some(index) { ">" } else { " " },
                row["id"].as_str().unwrap_or_default(),
                row["project"].as_str().unwrap_or_default(),
                row["by"].as_str().unwrap_or_default(),
                row["kind"].as_str().unwrap_or_default(),
                row["age_s"].as_u64().unwrap_or_default(),
                if row["state"] == "open" {
                    String::new()
                } else {
                    format!("  {}", row["state"].as_str().unwrap_or_default())
                }
            ),
            width,
        ));
        lines.push(format!(
            "  {}",
            clip(
                row["text"]
                    .as_str()
                    .unwrap_or_default()
                    .lines()
                    .next()
                    .unwrap_or_default(),
                width.saturating_sub(2)
            )
        ));
        if let Some(path) = row["path"].as_str().or(row["link"].as_str()) {
            lines.push(format!("  {}", clip(path, width.saturating_sub(2))));
        }
        if let Some(applies) = row["applies_to"].as_str() {
            lines.push(clip(&format!("  About: {applies}"), width));
        }
        if let Some(options) = row["options"].as_array() {
            for (n, option) in options.iter().enumerate() {
                lines.push(clip(
                    &format!("  {}. {}", n + 1, option.as_str().unwrap_or_default()),
                    width,
                ));
            }
        }
        if let Some(recommend) = row["recommend"].as_str() {
            lines.push(clip(&format!("  Recommended: {recommend}"), width));
        }
    }
    lines.push("".into());
    lines.push(clip(
        "↑/↓ select · Enter read · a answer · q/Esc close",
        width,
    ));
    lines.join("\n") + "\n"
}

struct Terminal;
impl Terminal {
    fn enter() -> Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        let guard = Self;
        crossterm::execute!(
            std::io::stdout(),
            crossterm::terminal::EnterAlternateScreen,
            crossterm::event::EnableBracketedPaste,
            crossterm::cursor::Hide
        )?;
        Ok(guard)
    }
}
impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = crossterm::execute!(
            std::io::stdout(),
            crossterm::cursor::Show,
            crossterm::event::DisableBracketedPaste,
            crossterm::terminal::LeaveAlternateScreen
        );
        let _ = crossterm::terminal::disable_raw_mode();
    }
}
fn watch(options: &List, herdr: bool) -> Result<()> {
    use crossterm::event::{self, Event as Input, KeyCode, KeyEventKind, KeyModifiers};
    let _terminal = Terminal::enter()?;
    let mut selected = 0usize;
    let mut detail = false;
    let mut offset = 0usize;
    let mut answer: Option<(String, String)> = None;
    let mut pan = 0usize;
    let mut status = String::new();
    let mut selected_id: Option<String> = None;
    loop {
        tasks::reconcile(herdr)?;
        let rows = list(options.project.as_deref(), options.all)?;
        if let Some(id) = &selected_id
            && let Some(index) = rows.iter().position(|r| r["id"] == *id)
        {
            selected = index;
        }
        selected = selected.min(rows.len().saturating_sub(1));
        selected_id = rows
            .get(selected)
            .and_then(|r| r["id"].as_str())
            .map(str::to_owned);
        let (width, height) = crossterm::terminal::size()?;
        let mut lines = if detail {
            rows.get(selected)
                .map(|row| detail_lines(row, width as usize, pan))
                .unwrap_or_default()
        } else {
            render(&rows, width as usize, Some(selected))
                .lines()
                .map(str::to_owned)
                .collect()
        };
        let room = (height as usize).saturating_sub(3).max(1);
        if !detail {
            offset = lines
                .iter()
                .position(|line| line.starts_with("> "))
                .unwrap_or_default()
                .saturating_sub(room / 2);
        }
        offset = offset.min(lines.len().saturating_sub(room));
        lines = lines.into_iter().skip(offset).take(room).collect();
        lines.push(clip(&status, (width as usize).saturating_sub(1)));
        if let Some((id, text)) = &answer {
            lines.push(clip(
                &format!(
                    "Answer {}: {text}▏  [Enter send · Esc cancel]",
                    &id[..id.len().min(8)]
                ),
                (width as usize).saturating_sub(1),
            ));
        }
        crossterm::execute!(
            std::io::stdout(),
            crossterm::cursor::MoveTo(0, 0),
            crossterm::terminal::Clear(crossterm::terminal::ClearType::All)
        )?;
        for line in lines {
            write!(std::io::stdout(), "{line}\r\n")?;
        }
        std::io::stdout().flush()?;
        if !event::poll(Duration::from_millis(500))? {
            continue;
        }
        let input = event::read()?;
        if let Input::Paste(paste) = &input
            && let Some((_, text)) = &mut answer
        {
            text.push_str(paste);
            continue;
        }
        let Input::Key(key) = input else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            break;
        }
        if let Some((id, text)) = &mut answer {
            match key.code {
                KeyCode::Esc => answer = None,
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => text.push(c),
                KeyCode::Enter => {
                    let command = Command::Answer {
                        id: id.clone(),
                        text: text.clone(),
                        file: None,
                    };
                    // The popup uses the same operation and actor check as the CLI.
                    status = match act(&command, herdr) {
                        Ok(_) => "Answer saved.".into(),
                        Err(e) => format!("{e:#}"),
                    };
                    answer = None;
                    detail = false;
                }
                _ => {}
            }
            continue;
        }
        match key.code {
            KeyCode::Backspace if detail => {
                detail = false;
                offset = 0;
            }
            KeyCode::Esc | KeyCode::Char('q') => break,
            KeyCode::Down | KeyCode::Char('j') if detail => offset = offset.saturating_add(1),
            KeyCode::Up | KeyCode::Char('k') if detail => offset = offset.saturating_sub(1),
            KeyCode::Right if detail => pan = pan.saturating_add(20),
            KeyCode::Left if detail => pan = pan.saturating_sub(20),
            KeyCode::Down | KeyCode::Char('j') => {
                selected = (selected + 1).min(rows.len().saturating_sub(1));
                selected_id = None;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                selected = selected.saturating_sub(1);
                selected_id = None;
            }
            KeyCode::Enter if !rows.is_empty() => {
                detail = !detail;
                offset = 0;
                pan = 0;
            }
            KeyCode::Char('a') if !rows.is_empty() => {
                answer = selected_id.clone().map(|id| (id, String::new()))
            }
            _ => {}
        }
    }
    Ok(())
}
fn detail_lines(row: &Value, width: usize, pan: usize) -> Vec<String> {
    let mut lines = vec![clip(
        &format!(
            "PCTL · Inbox · {}",
            row["state"].as_str().unwrap_or_default()
        ),
        width.saturating_sub(1),
    )];
    for key in [
        "id",
        "project",
        "by",
        "kind",
        "path",
        "link",
        "task",
        "applies_to",
    ] {
        if let Some(value) = row[key].as_str() {
            lines.push(clip(
                &format!("{key}: {}", value.chars().skip(pan).collect::<String>()),
                width.saturating_sub(1),
            ));
        }
    }
    lines.push(String::new());
    let mut body = row["text"].as_str().unwrap_or_default().to_owned();
    if let Some(options) = row["options"].as_array() {
        body.push_str("\n\nOptions:");
        for (n, option) in options.iter().enumerate() {
            body.push_str(&format!(
                "\n{}. {}",
                n + 1,
                option.as_str().unwrap_or_default()
            ));
        }
    }
    if let Some(recommend) = row["recommend"].as_str() {
        body.push_str(&format!("\n\nRecommended: {recommend}"));
    }
    if let Some(answer) = row["answer"]["text"].as_str() {
        body.push_str(&format!(
            "\n\nAnswer by {}:\n{answer}",
            row["answer"]["by"].as_str().unwrap_or_default()
        ));
    }
    if let Some(why) = row["withdraw"]["why"].as_str() {
        body.push_str(&format!(
            "\n\nWithdrawn by {}:\n{why}",
            row["withdraw"]["by"].as_str().unwrap_or_default()
        ));
    }
    if let Some(by) = row["applied"]["by"].as_str() {
        body.push_str(&format!(
            "\n\nApplied by {by}. Skill gap: {}",
            row["applied"]["skill_gap"]
                .as_bool()
                .map(|v| if v { "yes" } else { "no" })
                .unwrap_or("untagged")
        ));
        if let Some(note) = row["applied"]["note"].as_str() {
            body.push_str(&format!("\n{note}"));
        }
    }
    for line in body.lines() {
        let mut part = String::new();
        let mut used = 0;
        for c in clean(line).chars() {
            let n = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
            if used + n >= width.saturating_sub(1) {
                lines.push(std::mem::take(&mut part));
                used = 0;
            }
            part.push(c);
            used += n;
        }
        lines.push(part);
    }
    lines.push(String::new());
    lines.push(clip(
        "↑/↓ scroll · ←/→ pan · a answer · Backspace list · q/Esc close",
        width.saturating_sub(1),
    ));
    lines
}
