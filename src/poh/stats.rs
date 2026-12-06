use super::{
    inbox::Item,
    ledger::{Phase, TaskRecord, Terminal, Turn, Usage},
    roster::{Log, Outcome},
};
use anyhow::Result;
use serde::Serialize;
use std::collections::BTreeMap;

pub fn date(text: &str) -> std::result::Result<u64, String> {
    let invalid = || "since must be a valid UTC date YYYY-MM-DD (1970 or later)".to_owned();
    if text.len() != 10
        || text.as_bytes()[4] != b'-'
        || text.as_bytes()[7] != b'-'
        || !text
            .bytes()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
    {
        return Err(invalid());
    }
    let year: u64 = text[..4].parse().map_err(|_| invalid())?;
    let month: usize = text[5..7].parse().map_err(|_| invalid())?;
    let day: u64 = text[8..].parse().map_err(|_| invalid())?;
    let leap = |y: u64| y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400));
    let months = [
        31,
        if leap(year) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if year < 1970 || !(1..=12).contains(&month) || day == 0 || day > months[month - 1] {
        return Err(invalid());
    }
    let days: u64 = (1970..year).map(|y| if leap(y) { 366 } else { 365 }).sum();
    Ok((days + months[..month - 1].iter().sum::<u64>() + day - 1) * 86400)
}

#[derive(Default, Serialize)]
pub struct Tokens {
    input: Option<u64>,
    cached: Option<u64>,
    output: Option<u64>,
    reasoning: Option<u64>,
}
#[derive(Default, Serialize)]
pub struct Faults {
    failed_starts: u64,
    lost_runs: u64,
    cancelled_while_quiet: u64,
}
#[derive(Default, Serialize)]
pub struct Ratios {
    tasks: Option<f64>,
    turns: Option<f64>,
    judge_rounds: Option<f64>,
    inbox_filed: Option<f64>,
}
#[derive(Default, Serialize)]
pub struct Row {
    project: Option<String>,
    unit: Option<String>,
    accepted_units: u64,
    tasks: u64,
    turns: u64,
    judge_rounds: u64,
    first_start: Option<u64>,
    last_verdict: Option<u64>,
    wall_s: Option<u64>,
    tokens: Tokens,
    reworked_tasks: u64,
    abandoned_tasks: u64,
    inbox_filed: u64,
    inbox_answered: u64,
    inbox_applied: u64,
    platform_faults: Faults,
    per_accepted_unit: Ratios,
}
#[derive(Serialize)]
pub struct Scorecard {
    units: Vec<Row>,
    total: Row,
}
fn turns(record: &TaskRecord) -> BTreeMap<(u32, u32), &Turn> {
    record.turns.iter().map(|t| ((t.attempt, t.n), t)).collect()
}
fn first_start(record: &TaskRecord) -> u64 {
    record
        .turns
        .iter()
        .map(|t| t.started)
        .min()
        .unwrap_or(record.task.t)
}
fn sum(values: impl Iterator<Item = Option<u64>>) -> Option<u64> {
    let mut values = values.peekable();
    values.peek()?;
    values.try_fold(0u64, |total, n| total.checked_add(n?))
}
impl Row {
    fn count(records: &[&TaskRecord], inbox: &[&Item]) -> Self {
        let mut row = Self {
            tasks: records.len() as u64,
            judge_rounds: records.iter().filter(|r| r.task.judge).count() as u64,
            first_start: records.iter().map(|r| first_start(r)).min(),
            last_verdict: records.iter().flat_map(|r| &r.verdicts).map(|v| v.t).max(),
            reworked_tasks: records
                .iter()
                .filter(|r| r.verdicts.iter().any(|v| v.outcome == Outcome::Reworked))
                .count() as u64,
            abandoned_tasks: records
                .iter()
                .filter(|r| r.verdict().is_some_and(|v| v.outcome == Outcome::Abandoned))
                .count() as u64,
            inbox_filed: inbox.len() as u64,
            inbox_answered: inbox.iter().filter(|i| i.answer.is_some()).count() as u64,
            inbox_applied: inbox.iter().filter(|i| i.applied.is_some()).count() as u64,
            ..Self::default()
        };
        row.wall_s = row
            .first_start
            .zip(row.last_verdict)
            .map(|(start, end)| end.saturating_sub(start));
        let mut usage = vec![];
        for record in records {
            for ((attempt, n), turn) in turns(record) {
                row.turns += 1;
                row.platform_faults.failed_starts += u64::from(turn.start_failed);
                row.platform_faults.lost_runs += u64::from(turn.terminal == Some(Terminal::Lost));
                let phase = record.phases.iter().rev().find(|p| {
                    p.attempt == attempt && p.n == n && turn.ended.is_none_or(|end| p.t <= end)
                });
                row.platform_faults.cancelled_while_quiet += u64::from(
                    turn.terminal == Some(Terminal::Cancelled)
                        && phase.is_some_and(|p| p.phase == Phase::Quiet),
                );
                usage.push(
                    record
                        .usage
                        .iter()
                        .rev()
                        .find(|u| u.attempt == attempt && u.n == n),
                );
            }
        }
        let tokens =
            |field: fn(&Usage) -> Option<u64>| sum(usage.iter().map(|u| u.and_then(field)));
        row.tokens = Tokens {
            input: tokens(|u| u.input),
            cached: tokens(|u| u.cached),
            output: tokens(|u| u.output),
            reasoning: tokens(|u| u.reasoning),
        };
        row
    }
    fn ratios(&mut self) {
        let ratio = |n| (self.accepted_units > 0).then(|| n as f64 / self.accepted_units as f64);
        self.per_accepted_unit = Ratios {
            tasks: ratio(self.tasks),
            turns: ratio(self.turns),
            judge_rounds: ratio(self.judge_rounds),
            inbox_filed: ratio(self.inbox_filed),
        };
    }
}
#[derive(Default)]
struct Group<'a> {
    tasks: Vec<&'a TaskRecord>,
    inbox: Vec<&'a Item>,
}
pub fn read(project: Option<&str>, prefix: Option<&str>, since: Option<u64>) -> Result<Scorecard> {
    let roster = Log::new(super::roster::path()?).read()?;
    let mut groups = BTreeMap::<(String, Option<String>), Group<'_>>::new();
    for record in roster.tasks.values().filter(|r| {
        project.is_none_or(|p| p == r.task.project)
            && prefix.is_none_or(|p| r.task.unit.as_ref().is_some_and(|u| u.starts_with(p)))
    }) {
        groups
            .entry((record.task.project.clone(), record.task.unit.clone()))
            .or_default()
            .tasks
            .push(record);
    }
    groups.retain(|_, group| {
        since.is_none_or(|s| {
            group
                .tasks
                .iter()
                .map(|r| first_start(r))
                .min()
                .is_some_and(|t| t >= s)
        })
    });
    for item in roster
        .inbox
        .values()
        .filter(|i| project.is_none_or(|p| p == i.ask.project))
    {
        let linked = item
            .ask
            .task
            .as_ref()
            .or(item.ask.applies_to.as_ref())
            .and_then(|id| roster.tasks.get(id));
        if let Some(record) = linked {
            if let Some(group) =
                groups.get_mut(&(record.task.project.clone(), record.task.unit.clone()))
            {
                group.inbox.push(item);
            }
        } else if prefix.is_none() && since.is_none_or(|s| item.ask.t >= s) {
            groups
                .entry((item.ask.project.clone(), None))
                .or_default()
                .inbox
                .push(item);
        }
    }
    let mut units = vec![];
    for ((project, unit), group) in &groups {
        let mut row = Row::count(&group.tasks, &group.inbox);
        row.project = Some(project.clone());
        row.unit = unit.clone();
        row.accepted_units = u64::from(
            unit.is_some()
                && group
                    .tasks
                    .iter()
                    .any(|r| r.verdict().is_some_and(|v| v.outcome == Outcome::Accepted)),
        );
        row.ratios();
        units.push(row);
    }
    let tasks: Vec<_> = groups.values().flat_map(|g| &g.tasks).copied().collect();
    let inbox: Vec<_> = groups.values().flat_map(|g| &g.inbox).copied().collect();
    let mut total = Row::count(&tasks, &inbox);
    total.accepted_units = units.iter().map(|r| r.accepted_units).sum();
    total.wall_s = sum(units.iter().filter(|r| r.tasks > 0).map(|r| r.wall_s));
    total.ratios();
    Ok(Scorecard { units, total })
}
pub fn table(card: &Scorecard) -> String {
    let mut text = "| Project | Unit | Accepted | Tasks | Tasks/accepted | Turns | Turns/accepted | Judges | Judges/accepted | Wall s | Tokens in/cached/out/reasoning | Reworked | Abandoned | Inbox | Inbox/accepted | Answered | Applied | Failed starts | Lost runs | Quiet cancels |\n|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|\n".to_owned();
    let number = |n: Option<u64>| n.map_or_else(|| "-".into(), |n| n.to_string());
    let ratio = |n: Option<f64>| n.map_or_else(|| "-".into(), |n| format!("{n:.2}"));
    let cell = |s: &str| {
        crate::conversation::mask(s)
            .replace('|', "\\|")
            .replace(['\n', '\r'], " ")
    };
    for row in card.units.iter().chain([&card.total]) {
        text.push_str(&format!("| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {}/{}/{}/{} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            cell(row.project.as_deref().unwrap_or("")), cell(row.unit.as_deref().unwrap_or(if row.project.is_some() { "(unassigned)" } else { "Total" })),
            row.accepted_units, row.tasks, ratio(row.per_accepted_unit.tasks), row.turns, ratio(row.per_accepted_unit.turns), row.judge_rounds, ratio(row.per_accepted_unit.judge_rounds), number(row.wall_s),
            number(row.tokens.input), number(row.tokens.cached), number(row.tokens.output), number(row.tokens.reasoning), row.reworked_tasks, row.abandoned_tasks,
            row.inbox_filed, ratio(row.per_accepted_unit.inbox_filed), row.inbox_answered, row.inbox_applied, row.platform_faults.failed_starts, row.platform_faults.lost_runs, row.platform_faults.cancelled_while_quiet));
    }
    text
}
