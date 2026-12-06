use super::roster::Outcome;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    Read,
    Folder,
    Open,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Executor {
    Headless,
    Tui,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Task {
    pub t: u64,
    pub id: String,
    pub project: String,
    pub goal: String,
    pub done: String,
    pub brief: PathBuf,
    pub access: Access,
    pub net: bool,
    #[serde(default)]
    pub writable: Vec<PathBuf>,
    #[serde(default)]
    pub project_root: Option<PathBuf>,
    #[serde(default)]
    pub writable_control: Vec<PathBuf>,
    #[serde(default)]
    pub deny_read: Vec<PathBuf>,
    #[serde(default)]
    pub access_profile: Option<PathBuf>,
    #[serde(default)]
    pub lock: Option<String>,
    #[serde(default)]
    pub lock_wait: bool,
    #[serde(default)]
    pub lock_order: u64,
    pub by: String,
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub judge: bool,
    #[serde(default)]
    pub brief_sha256: String,
    #[serde(default)]
    pub author_conversation: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Run {
    pub t: u64,
    pub task: String,
    pub attempt: u32,
    pub harness: String,
    pub model: String,
    pub effort: String,
    pub why: String,
    pub executor: Executor,
    pub cwd: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<PathBuf>,
    pub runner_pid: u32,
    pub timeout_s: u64,
    #[serde(default = "default_start_timeout_s")]
    pub start_timeout_s: u64,
    #[serde(default = "default_quiet_after_s")]
    pub quiet_after_s: u64,
    #[serde(default = "default_loop_after")]
    pub loop_after: u32,
    #[serde(default = "default_loop_window_s")]
    pub loop_window_s: u64,
}
fn default_start_timeout_s() -> u64 {
    120
}
fn default_loop_after() -> u32 {
    3
}
fn default_loop_window_s() -> u64 {
    20 * 60
}
fn default_quiet_after_s() -> u64 {
    15 * 60
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Phase {
    Active,
    Tool { name: String },
    WaitingHeavy,
    WaitingLock { name: String },
    Limited { until: Option<ValueTime> },
    Quiet,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PhaseChange {
    pub t: u64,
    pub task: String,
    pub attempt: u32,
    pub n: u32,
    pub phase: Phase,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Quiet {
    pub t: u64,
    pub task: String,
    pub attempt: u32,
    pub n: u32,
    pub since: u64,
    pub last_progress: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Loop {
    pub t: u64,
    pub task: String,
    pub attempt: u32,
    pub n: u32,
    pub since: u64,
    pub compactions: u32,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TurnKind {
    First,
    Follow,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Terminal {
    Ok,
    Failed,
    Limited,
    Timeout,
    Cancelled,
    Lost,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Turn {
    pub t: u64,
    pub task: String,
    pub attempt: u32,
    pub n: u32,
    pub kind: TurnKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
    pub started: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal: Option<Terminal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<ValueTime>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub start_failed: bool,
    /// Which deadline or request stopped the harness, when the runner stopped it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forced: Option<Forced>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Forced {
    pub by: ForcedBy,
    /// On the stopping deadline's own clock: from the harness launch for the start deadline, from
    /// the turn's start for the timeout and for a cancel.
    pub after_ms: u64,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ForcedBy {
    StartDeadline,
    Timeout,
    Cancel,
}
/// Retry observations retain their native representation (epoch, milliseconds, or text).
pub type ValueTime = serde_json::Value;
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ResultStatus {
    Done,
    NeedsInput,
    Failed,
    EndedWithoutResult,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Report {
    pub t: u64,
    pub task: String,
    pub attempt: u32,
    pub n: u32,
    pub status: ResultStatus,
    pub summary: String,
    pub paths: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Verdict {
    pub t: u64,
    pub task: String,
    pub outcome: Outcome,
    pub checked: String,
    #[serde(default)]
    pub adopted: Option<String>,
    pub by: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Told {
    pub t: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub task: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub transition: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub n: u32,
}
fn is_zero(n: &u32) -> bool {
    *n == 0
}
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Usage {
    pub t: u64,
    pub task: String,
    pub attempt: u32,
    pub n: u32,
    pub host: String,
    pub harness: String,
    pub model_requested: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_used: Option<String>,
    pub effort: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_reported: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_kind: Option<String>,
    pub wall_s: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Handover {
    pub id: String,
    pub predecessor: Option<String>,
    pub conversation: Option<String>,
    pub memory: Option<PathBuf>,
    #[serde(default)]
    pub told: bool,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FollowError {
    pub t: u64,
    pub task: String,
    pub reason: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct QueuedFollow {
    pub t: u64,
    pub task: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TaskRecord {
    pub task: Task,
    pub runs: Vec<Run>,
    pub turns: Vec<Turn>,
    pub results: Vec<Report>,
    pub verdicts: Vec<Verdict>,
    pub told: Vec<Told>,
    pub quiet: Vec<Quiet>,
    pub phases: Vec<PhaseChange>,
    pub pending_follow: Option<QueuedFollow>,
    pub follow_errors: Vec<FollowError>,
    pub loops: Vec<Loop>,
    pub usage: Vec<Usage>,
    pub verdict_for: Option<(u32, u32)>,
}
impl TaskRecord {
    pub fn new(task: Task) -> Self {
        Self {
            task,
            runs: vec![],
            turns: vec![],
            results: vec![],
            verdicts: vec![],
            told: vec![],
            quiet: vec![],
            phases: vec![],
            pending_follow: None,
            follow_errors: vec![],
            loops: vec![],
            usage: vec![],
            verdict_for: None,
        }
    }
    pub fn run(&self) -> Option<&Run> {
        self.runs.last()
    }
    pub fn turn(&self) -> Option<&Turn> {
        self.turns.last()
    }
    pub fn result(&self) -> Option<&Report> {
        self.turn().and_then(|turn| {
            self.results
                .iter()
                .rev()
                .find(|r| r.attempt == turn.attempt && r.n == turn.n)
        })
    }
    pub fn verdict(&self) -> Option<&Verdict> {
        self.verdicts
            .last()
            .filter(|_| self.verdict_for == self.turn().map(|t| (t.attempt, t.n)))
    }
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Queued,
    Running,
    NeedsInput,
    Reported,
    Limited,
    Lost,
    Accepted,
    Reworked,
    Escalated,
    Abandoned,
}

enum StateRule {
    Verdict,
    Queued,
    Running,
    LostRunner,
    NeedsInput,
    Result,
    Limited,
    Lost,
    OtherTerminal,
}
const STATE_RULES: [StateRule; 9] = [
    StateRule::Verdict,
    StateRule::Queued,
    StateRule::Running,
    StateRule::LostRunner,
    StateRule::NeedsInput,
    StateRule::Result,
    StateRule::Limited,
    StateRule::Lost,
    StateRule::OtherTerminal,
];

pub fn state(
    turn: Option<&Turn>,
    report: Option<&Report>,
    verdict: Option<&Verdict>,
    alive: bool,
) -> State {
    for rule in STATE_RULES {
        let result = match rule {
            StateRule::Verdict => verdict.map(|v| match v.outcome {
                Outcome::Accepted => State::Accepted,
                Outcome::Reworked => State::Reworked,
                Outcome::Escalated => State::Escalated,
                Outcome::Abandoned => State::Abandoned,
            }),
            StateRule::Queued => turn.is_none().then_some(State::Queued),
            StateRule::Running => turn
                .is_some_and(|t| t.ended.is_none() && alive)
                .then_some(State::Running),
            StateRule::LostRunner => turn
                .is_some_and(|t| t.ended.is_none() && !alive)
                .then_some(State::Lost),
            StateRule::NeedsInput => report
                .is_some_and(|r| r.status == ResultStatus::NeedsInput)
                .then_some(State::NeedsInput),
            StateRule::Result => report.is_some().then_some(State::Reported),
            StateRule::Limited => turn
                .is_some_and(|t| t.terminal == Some(Terminal::Limited))
                .then_some(State::Limited),
            StateRule::Lost => turn
                .is_some_and(|t| t.terminal == Some(Terminal::Lost))
                .then_some(State::Lost),
            StateRule::OtherTerminal => Some(State::Reported),
        };
        if let Some(state) = result {
            return state;
        }
    }
    unreachable!("the final state rule is total")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_runs_default_to_fifteen_minutes_of_stream_silence() {
        let old = serde_json::json!({
            "t":1, "task":"task", "attempt":1, "harness":"codex", "model":"example",
            "effort":"low", "why":"fixture", "executor":"headless", "cwd":"/tmp/project",
            "runner_pid":42, "timeout_s":14400
        });
        let mut run: Run = serde_json::from_value(old).unwrap();
        assert_eq!(run.quiet_after_s, 900);
        run.quiet_after_s = 0;
        let saved = serde_json::to_value(&run).unwrap();
        assert_eq!(
            serde_json::from_value::<Run>(saved).unwrap().quiet_after_s,
            0
        );
    }
    fn turn(terminal: Option<Terminal>) -> Turn {
        Turn {
            t: 1,
            task: "task".into(),
            attempt: 1,
            n: 1,
            kind: TurnKind::First,
            cwd: None,
            conversation: None,
            started: 1,
            ended: terminal.map(|_| 2),
            exit: None,
            terminal,
            retry_after: None,
            start_failed: false,
            forced: None,
        }
    }
    fn report(status: ResultStatus) -> Report {
        Report {
            t: 2,
            task: "task".into(),
            attempt: 1,
            n: 1,
            status,
            summary: "question".into(),
            paths: vec![],
            question: Some("which?".into()),
        }
    }
    #[test]
    fn queued_without_a_turn() {
        assert_eq!(state(None, None, None, false), State::Queued);
    }
    #[test]
    fn running_with_live_runner() {
        assert_eq!(state(Some(&turn(None)), None, None, true), State::Running);
    }
    #[test]
    fn lost_when_unfinished_runner_disappears() {
        assert_eq!(state(Some(&turn(None)), None, None, false), State::Lost);
    }
    #[test]
    fn needs_input_from_question_result() {
        assert_eq!(
            state(
                Some(&turn(Some(Terminal::Ok))),
                Some(&report(ResultStatus::NeedsInput)),
                None,
                false
            ),
            State::NeedsInput
        );
    }
    #[test]
    fn reported_for_each_other_result() {
        for status in [
            ResultStatus::Done,
            ResultStatus::Failed,
            ResultStatus::EndedWithoutResult,
        ] {
            assert_eq!(
                state(
                    Some(&turn(Some(Terminal::Ok))),
                    Some(&report(status)),
                    None,
                    false
                ),
                State::Reported
            );
        }
    }
    #[test]
    fn limited_terminal() {
        assert_eq!(
            state(Some(&turn(Some(Terminal::Limited))), None, None, false),
            State::Limited
        );
    }
    #[test]
    fn lost_terminal() {
        assert_eq!(
            state(Some(&turn(Some(Terminal::Lost))), None, None, false),
            State::Lost
        );
    }
    #[test]
    fn other_terminal_rows_are_reported() {
        for terminal in [
            Terminal::Ok,
            Terminal::Failed,
            Terminal::Timeout,
            Terminal::Cancelled,
        ] {
            assert_eq!(
                state(Some(&turn(Some(terminal))), None, None, false),
                State::Reported
            );
        }
    }
    #[test]
    fn verdict_precedes_result_for_each_outcome() {
        for (outcome, expected) in [
            (Outcome::Accepted, State::Accepted),
            (Outcome::Reworked, State::Reworked),
            (Outcome::Escalated, State::Escalated),
            (Outcome::Abandoned, State::Abandoned),
        ] {
            let verdict = Verdict {
                t: 3,
                task: "task".into(),
                outcome,
                checked: "evidence".into(),
                adopted: None,
                by: "person".into(),
            };
            assert_eq!(
                state(
                    Some(&turn(Some(Terminal::Ok))),
                    Some(&report(ResultStatus::Done)),
                    Some(&verdict),
                    false
                ),
                expected
            );
        }
    }
}
