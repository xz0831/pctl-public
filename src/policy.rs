//! One table for "which caller, in which state, gets which rule" (design:
//! `handoff/design/actor-table/DECISION.md`). `do_action` asks `decide` before a mechanism runs; a
//! refusal returns at once, and an allowance is a `Permit` that the mechanism takes instead of a
//! caller, so a mechanism never learns who called. Families move in one at a time: a row that is
//! still `Row::Legacy` keeps its rules inside `do_action`, and `tests/doors_meta.rs` pins that list
//! so it only shrinks.
//!
//! Two contracts are made by types, not by habit: a row names every caller in its own `Column` (a
//! caller added to `Caller` fails every row that does not name it), and the mechanism takes a
//! `Permit<P>` that carries the validated request, so it never gets a request beside a permit made
//! for another.
use crate::{
    Core,
    action::{ActionKind, Actor},
};

// ---------------------------------------------------------------- who

/// Who acts, as the table sees it. Resolved once at the door (`Who`), never again inside a rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caller {
    /// The app on a screen.
    App,
    /// The phone page.
    Phone,
    /// A command in a person's own terminal: no `PCTL_AGENT_ID`, not a pane of this server.
    Shell,
    /// A session's own harness, or a plain command under it (`PCTL_AGENT_ID` set).
    Agent,
    /// A registered session, with the same permissions as every other agent.
    Admin,
    /// A harness nested under a session's harness that inherited its id.
    Child,
    /// A pane of this server without `PCTL_AGENT_ID`: an agent that cleared it, or a person's bash
    /// cell. Found by ancestry (`app::agent_caller`).
    Unnamed,
    /// The owner's own automation.
    Auto,
}

impl Caller {
    pub const ALL: [Caller; 8] = [
        Caller::App,
        Caller::Phone,
        Caller::Shell,
        Caller::Agent,
        Caller::Admin,
        Caller::Child,
        Caller::Unnamed,
        Caller::Auto,
    ];
    /// What `Actor` plus two facts about it say, in the one place that maps them. `admin`: the
    /// actor is a registered session. `in_pane`: a shell that is a pane of this server.
    pub fn classify(actor: &Actor, admin: bool, in_pane: bool) -> Caller {
        match actor {
            Actor::Person { device } if device.starts_with("phone") => Caller::Phone,
            Actor::Person { .. } => Caller::App,
            Actor::Agent { .. } if admin => Caller::Admin,
            Actor::Agent { .. } => Caller::Agent,
            Actor::Child { .. } | Actor::Detached { .. } => Caller::Child,
            Actor::Unbound { .. } | Actor::Unnamed => Caller::Unnamed,
            Actor::Shell if in_pane => Caller::Unnamed,
            Actor::Shell => Caller::Shell,
            Actor::Auto { .. } => Caller::Auto,
        }
    }
}

/// One value per caller, every one named. A row is a `Column`, so a caller added to `Caller` has to
/// be given its rules in every row: `get` stops building, and so does every row that is a literal.
///
/// A row that leaves a caller out does not build:
///
/// ```compile_fail,E0063
/// use pctl::policy::Column;
/// let _ = Column { app: 0, phone: 0, shell: 0, agent: 0, admin: 0, child: 0, unnamed: 0 };
/// ```
#[derive(Clone, Copy, Debug)]
pub struct Column<T> {
    pub app: T,
    pub phone: T,
    pub shell: T,
    pub agent: T,
    pub admin: T,
    pub child: T,
    pub unnamed: T,
    pub auto: T,
}

impl<T> Column<T> {
    pub const fn get(&self, caller: Caller) -> &T {
        match caller {
            Caller::App => &self.app,
            Caller::Phone => &self.phone,
            Caller::Shell => &self.shell,
            Caller::Agent => &self.agent,
            Caller::Admin => &self.admin,
            Caller::Child => &self.child,
            Caller::Unnamed => &self.unnamed,
            Caller::Auto => &self.auto,
        }
    }
}

// `Caller::ALL` lists every column: a variant added to the enum and to `Column` but not to `ALL`
// changes the size of one and not the other.
const _: () = assert!(std::mem::size_of::<Column<u8>>() == Caller::ALL.len());

/// The caller, resolved, with the words the logs keep.
#[derive(Clone, Debug)]
pub struct Who {
    pub caller: Caller,
    /// `agent:<id>`, `child:<id>:<program>:<pid>`, `person:<device>`, `shell`, `auto:<rule>`.
    pub label: String,
    /// The calling session's agent id, or the parent's project context for a child.
    pub agent: Option<String>,
    /// The name of that session's project, read with the rest of the caller before any rule runs.
    pub project: Option<String>,
}

/// The name of the project a registered session belongs to.
pub fn project_of(core: &Core, agent: &str) -> Option<String> {
    let r = core.registry().ok()?;
    let a = r.agents.iter().find(|a| a.id == agent)?;
    r.projects
        .iter()
        .find(|p| p.id == a.project_id)
        .map(|p| p.name.clone())
}

impl Who {
    /// The answers `Actor::is_agent` and `Actor::admin` give today, as one value. The ancestry walk
    /// runs only for a shell, as `is_agent` does.
    pub fn from_actor(core: &Core, actor: &Actor) -> Who {
        let admin = actor.admin(core).is_some();
        let in_pane = matches!(actor, Actor::Shell) && crate::app::agent_caller(core);
        let agent = match actor {
            Actor::Agent { id } | Actor::Child { id, .. } | Actor::Detached { id, .. } => {
                Some(id.clone())
            }
            _ => None,
        };
        Who {
            caller: Caller::classify(actor, admin, in_pane),
            label: actor.label(),
            project: agent.as_deref().and_then(|a| project_of(core, a)),
            agent,
        }
    }
    /// The CLI's door: the caller as the environment and the process table name it.
    pub fn resolve(core: &Core) -> Who {
        Who::from_actor(core, &Actor::from_env(core))
    }
}

// ---------------------------------------------------------------- state

/// What a session's run is, for the rules that depend on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Run {
    Na,
    /// A run whose program lives.
    Live,
    /// A run whose program quit and whose pane is dead.
    Dead,
    /// A registered session with no run.
    None,
}

/// What kind of session is acted on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Na,
    Harness,
    Shell,
    Reader,
}

/// What the caller put in the request that a rule asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Said {
    Na,
    /// No outcome was given.
    Nothing,
    Outcome,
}

/// The state of the thing acted on, observed once per call. An axis a row does not declare is `Na`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Facts {
    pub caller: Caller,
    pub run: Run,
    pub target: Target,
    pub said: Said,
}

impl Facts {
    pub const fn of(caller: Caller) -> Facts {
        Facts {
            caller,
            run: Run::Na,
            target: Target::Na,
            said: Said::Na,
        }
    }
}

/// The registration and the run of the session a rule was decided on. It rides in the `Permit`, so
/// a mechanism that ends or restarts a run acts on the run the rule saw (or refuses, `stale_run`),
/// never on whatever run the session has by then.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    pub agent: Option<String>,
    pub run: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Run,
    Target,
    Said,
}

// ---------------------------------------------------------------- the table

/// How one mechanism differs by caller, named; the arm takes it from the permit instead of asking
/// who called.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Run the mechanism with its own checks.
    Plain,
    /// Only what belongs to the caller's own project (and, for a close, the sessions it started).
    OwnProject,
    /// Any project, still not the calling session itself.
    AnyProject,
    /// A person decided (the app, the phone, the owner's automation): the run they saw is stopped and
    /// the worktree is kept.
    Decides,
    /// A person decided: a run whose program quit is ended first (#218), then the action goes on.
    EndDeadRunFirst,
    /// A session with no run is started again in its conversation instead (#247).
    StartInstead,
}

/// A refusal, word for word as the door prints it (`agent_caller: …`): a contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reason(pub &'static str);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Then {
    Allow(Mode),
    Refuse(Reason),
}

/// Which states a cell covers. An empty slice means any.
#[derive(Clone, Copy)]
pub struct When {
    pub run: &'static [Run],
    pub target: &'static [Target],
    pub said: &'static [Said],
}

pub const ANY: When = When {
    run: &[],
    target: &[],
    said: &[],
};

impl When {
    fn matches(&self, f: &Facts) -> bool {
        fn has<T: PartialEq>(set: &[T], v: T) -> bool {
            set.is_empty() || set.contains(&v)
        }
        has(self.run, f.run) && has(self.target, f.target) && has(self.said, f.said)
    }
    fn axes(&self) -> impl Iterator<Item = Axis> {
        [
            (!self.run.is_empty()).then_some(Axis::Run),
            (!self.target.is_empty()).then_some(Axis::Target),
            (!self.said.is_empty()).then_some(Axis::Said),
        ]
        .into_iter()
        .flatten()
    }
}

/// One rule of one caller's column: the first whose `when` matches wins, so a column reads top-down,
/// the specific refusals and then the general allowance.
#[derive(Clone, Copy)]
pub struct Rule {
    pub when: When,
    pub then: Then,
}

pub const fn rule(when: When, then: Then) -> Rule {
    Rule { when, then }
}

pub type Rules = &'static [Rule];

pub enum Row {
    /// Not moved yet: its rules are still in `do_action`.
    Legacy { by: Column<Rules> },
    Cells {
        /// The axes this action's rules look at; the probes are their product.
        axes: &'static [Axis],
        by: Column<Rules>,
    },
}

/// Documents (moved first, as the pilot). Every row names all eight callers.
const PLAIN: Rules = &[rule(ANY, Then::Allow(Mode::Plain))];
const NEEDS_SESSION: Rules = &[rule(
    ANY,
    Then::Refuse(Reason("nested_harness: a child is not the session itself")),
)];
const NOT_THE_PERSONS_READ: Rules = &[rule(
    ANY,
    Then::Refuse(Reason(
        "agent_caller: only the person opening a document marks it read",
    )),
)];
static PROJECT_ORDER: Row = Row::Cells {
    axes: &[],
    by: Column {
        app: PLAIN,
        phone: PLAIN,
        shell: PLAIN,
        agent: PLAIN,
        admin: PLAIN,
        child: NEEDS_SESSION,
        unnamed: PLAIN,
        auto: PLAIN,
    },
};
static DOC_READ: Row = Row::Cells {
    axes: &[],
    by: Column {
        app: PLAIN,
        phone: PLAIN,
        shell: PLAIN,
        agent: NOT_THE_PERSONS_READ,
        admin: NOT_THE_PERSONS_READ,
        child: NOT_THE_PERSONS_READ,
        unnamed: NOT_THE_PERSONS_READ,
        auto: PLAIN,
    },
};
/// A pane without a session id (`Unnamed`) has no project to name and is not limited, as before.
static DOC_DONE: Row = Row::Cells {
    axes: &[],
    by: Column {
        app: PLAIN,
        phone: PLAIN,
        shell: PLAIN,
        agent: PLAIN,
        admin: PLAIN,
        child: NEEDS_SESSION,
        unnamed: PLAIN,
        auto: PLAIN,
    },
};
/// Sessions. A person (the app, the phone) and the owner's automation end a dead run before a start
/// or a remove, as before; every other caller leaves it to the mechanism, which refuses a run that
/// exists (an exit is not completion).
const END_DEAD_FIRST: Rules = &[
    rule(
        When {
            run: &[Run::Dead],
            ..ANY
        },
        Then::Allow(Mode::EndDeadRunFirst),
    ),
    rule(ANY, Then::Allow(Mode::Plain)),
];
/// A restart of a session with no run starts it, for every caller.
const START_IF_NO_RUN: Rules = &[
    rule(
        When {
            run: &[Run::None],
            ..ANY
        },
        Then::Allow(Mode::StartInstead),
    ),
    rule(ANY, Then::Allow(Mode::Plain)),
];
static SESSION_START_OR_REMOVE: Row = Row::Cells {
    axes: &[Axis::Run],
    by: Column {
        app: END_DEAD_FIRST,
        phone: END_DEAD_FIRST,
        shell: PLAIN,
        agent: PLAIN,
        admin: PLAIN,
        child: NEEDS_SESSION,
        unnamed: PLAIN,
        auto: END_DEAD_FIRST,
    },
};
static SESSION_RESTART: Row = Row::Cells {
    axes: &[Axis::Run],
    by: Column {
        app: START_IF_NO_RUN,
        phone: START_IF_NO_RUN,
        shell: START_IF_NO_RUN,
        agent: START_IF_NO_RUN,
        admin: START_IF_NO_RUN,
        child: NEEDS_SESSION,
        unnamed: START_IF_NO_RUN,
        auto: START_IF_NO_RUN,
    },
};
/// Closing a session. Every session can close across projects, with an explicit outcome.
const OUTCOME_REQUIRED: Reason = Reason(
    "outcome_required: say how it went: --outcome accepted|reworked|escalated|abandoned [--note …]",
);
const NO_OUTCOME: When = When {
    said: &[Said::Nothing],
    ..ANY
};
const CLOSE_ANY: Rules = &[
    rule(NO_OUTCOME, Then::Refuse(OUTCOME_REQUIRED)),
    rule(ANY, Then::Allow(Mode::AnyProject)),
];
const CLOSE_UNNAMED: Rules = &[
    rule(NO_OUTCOME, Then::Refuse(OUTCOME_REQUIRED)),
    rule(
        ANY,
        Then::Refuse(Reason(
            "context_missing: restore your session identity before closing a session",
        )),
    ),
];
const DECIDES: Rules = &[rule(ANY, Then::Allow(Mode::Decides))];
static SESSION_END: Row = Row::Cells {
    axes: &[Axis::Said],
    by: Column {
        app: DECIDES,
        phone: DECIDES,
        shell: PLAIN,
        agent: CLOSE_ANY,
        admin: CLOSE_ANY,
        child: NEEDS_SESSION,
        unnamed: CLOSE_UNNAMED,
        auto: DECIDES,
    },
};
static SESSION_COMMAND: Row = Row::Cells {
    axes: &[],
    by: Column {
        app: PLAIN,
        phone: PLAIN,
        shell: PLAIN,
        agent: PLAIN,
        admin: PLAIN,
        child: NEEDS_SESSION,
        unnamed: PLAIN,
        auto: PLAIN,
    },
};
/// Actions without a rule by caller: the mechanism's own checks decide.
static OPEN: Row = Row::Cells {
    axes: &[],
    by: Column {
        app: PLAIN,
        phone: PLAIN,
        shell: PLAIN,
        agent: PLAIN,
        admin: PLAIN,
        child: PLAIN,
        unnamed: PLAIN,
        auto: PLAIN,
    },
};

/// Legacy mechanisms keep their other rules; a child cannot borrow session authority at entry.
static SESSION_IDENTITY: Row = Row::Legacy {
    by: Column {
        app: PLAIN,
        phone: PLAIN,
        shell: PLAIN,
        agent: PLAIN,
        admin: PLAIN,
        child: NEEDS_SESSION,
        unnamed: PLAIN,
        auto: PLAIN,
    },
};
static LEGACY_OPEN: Row = Row::Legacy {
    by: Column {
        app: PLAIN,
        phone: PLAIN,
        shell: PLAIN,
        agent: PLAIN,
        admin: PLAIN,
        child: PLAIN,
        unnamed: PLAIN,
        auto: PLAIN,
    },
};

pub(crate) fn legacy_child_refused(kind: ActionKind) -> bool {
    let Row::Legacy { by } = row(kind) else {
        return false;
    };
    matches!(by.child.first().map(|r| r.then), Some(Then::Refuse(_)))
}

/// Exhaustive: an `ActionKind` without a row does not build.
pub fn row(kind: ActionKind) -> &'static Row {
    match kind {
        ActionKind::ProjectOrder => &PROJECT_ORDER,
        ActionKind::DocRead => &DOC_READ,
        ActionKind::DocDone => &DOC_DONE,
        ActionKind::DocAsk | ActionKind::DocOpen | ActionKind::DocClose => &OPEN,
        ActionKind::SessionStart | ActionKind::SessionRemove => &SESSION_START_OR_REMOVE,
        ActionKind::SessionRestart => &SESSION_RESTART,
        ActionKind::SessionStop | ActionKind::SessionRename => &SESSION_COMMAND,
        ActionKind::SessionEnd => &SESSION_END,
        ActionKind::SetMain
        | ActionKind::ProjectRename
        | ActionKind::ProjectRemove
        | ActionKind::ProjectRoot
        | ActionKind::Keys
        | ActionKind::Paste
        | ActionKind::Interrupt
        | ActionKind::Submit
        | ActionKind::ChildStop => &SESSION_IDENTITY,
        ActionKind::Note | ActionKind::ProjectAdd => &LEGACY_OPEN,
    }
}

/// What a mechanism is asked to do: one type per action, which names the action. A `Permit<R>` can
/// therefore only be made for `R::KIND` and only be taken by a mechanism that wants an `R`.
pub trait Request {
    const KIND: ActionKind;
}

/// Permission to run one mechanism on one request, in one mode. Only `decide` makes one, and the
/// validated request travels inside it, so a mechanism that takes a `Permit` has nothing else to
/// be handed and cannot be run on a request the table did not see. The caller's own scope (its
/// project) is read before the rule runs and rides along; the mechanism checks it again under its
/// lock (`scope`, `agent`).
///
/// A permit cannot be built outside this module:
///
/// ```compile_fail,E0451
/// use pctl::{action::ActionKind, policy::{Mode, Permit}};
/// let _ = Permit { mode: Mode::Plain, scope: None, agent: None, seen: Default::default(), payload: () };
/// ```
#[derive(Debug)]
pub struct Permit<R> {
    mode: Mode,
    scope: Option<String>,
    agent: Option<String>,
    seen: Seen,
    payload: R,
}

impl<R: Request> Permit<R> {
    pub fn kind(&self) -> ActionKind {
        R::KIND
    }
    pub fn mode(&self) -> Mode {
        self.mode
    }
    /// With `Mode::OwnProject`: the caller's project as it was read before the rule ran (none when
    /// the caller is not a registered session).
    pub fn scope(&self) -> Option<&str> {
        self.scope.as_deref()
    }
    /// The calling session's agent id, to read its project again under the mechanism's lock.
    pub fn agent(&self) -> Option<&str> {
        self.agent.as_deref()
    }
    /// The registration and run of the target as the rule saw them.
    pub fn seen(&self) -> &Seen {
        &self.seen
    }
    pub fn payload(&self) -> &R {
        &self.payload
    }
    pub fn into_payload(self) -> R {
        self.payload
    }
}

/// The only function `do_action` calls to learn a rule. A kind that has not moved never reaches
/// it; a hole in a moved row is a bug that `audit_row` finds before it ships.
pub fn decide<R: Request>(
    who: &Who,
    f: &Facts,
    seen: Seen,
    payload: R,
) -> Result<Permit<R>, Reason> {
    let kind = R::KIND;
    let Row::Cells { by, .. } = row(kind) else {
        unreachable!("{kind:?} has not moved into the table");
    };
    match by
        .get(f.caller)
        .iter()
        .find(|r| r.when.matches(f))
        .map(|r| r.then)
    {
        Some(Then::Allow(mode)) => Ok(Permit {
            mode,
            scope: (mode == Mode::OwnProject)
                .then(|| who.project.clone())
                .flatten(),
            agent: who.agent.clone(),
            seen,
            payload,
        }),
        Some(Then::Refuse(reason)) => Err(reason),
        None => unreachable!("{kind:?} has no rule for {f:?}"),
    }
}

// ---------------------------------------------------------------- the checks

/// Every caller times the product of the axes the row declares (the rest `Na`).
pub fn probes(axes: &[Axis]) -> Vec<Facts> {
    let mut out = vec![];
    for caller in Caller::ALL {
        let mut set = vec![Facts::of(caller)];
        for axis in axes {
            let mut next = vec![];
            for f in &set {
                match axis {
                    Axis::Run => next
                        .extend([Run::Live, Run::Dead, Run::None].map(|run| Facts { run, ..*f })),
                    Axis::Target => next.extend(
                        [Target::Harness, Target::Shell, Target::Reader]
                            .map(|target| Facts { target, ..*f }),
                    ),
                    Axis::Said => {
                        next.extend([Said::Nothing, Said::Outcome].map(|said| Facts { said, ..*f }))
                    }
                }
            }
            set = next;
        }
        out.extend(set);
    }
    out
}

/// What is wrong with a row, in words; empty when it is sound. Each caller's column must (1) answer
/// every probe, (2) have no rule that is never the first match (a shadowed rule never runs),
/// (3) look only at the axes the row declares, and (4) give every refusal words.
pub fn audit_row(name: &str, axes: &[Axis], by: &Column<Rules>) -> Vec<String> {
    let mut bad = vec![];
    for caller in Caller::ALL {
        let rules = *by.get(caller);
        let mut used = vec![false; rules.len()];
        for f in probes(axes).into_iter().filter(|f| f.caller == caller) {
            match rules.iter().position(|r| r.when.matches(&f)) {
                Some(i) => used[i] = true,
                None => bad.push(format!("{name}: {caller:?} has no rule for {f:?}")),
            }
        }
        for (i, r) in rules.iter().enumerate() {
            if !used[i] {
                bad.push(format!(
                    "{name}: {caller:?} rule {i} is never the first match"
                ));
            }
            for axis in r.when.axes() {
                if !axes.contains(&axis) {
                    bad.push(format!(
                        "{name}: {caller:?} rule {i} reads {axis:?}, which the row does not declare"
                    ));
                }
            }
            if let Then::Refuse(Reason(say)) = r.then
                && say.trim().is_empty()
            {
                bad.push(format!("{name}: {caller:?} rule {i} refuses without words"));
            }
        }
    }
    bad
}

#[cfg(test)]
mod tests {
    use super::*;
    use Caller::*;

    const PLAIN: Rules = &[rule(ANY, Then::Allow(Mode::Plain))];
    const NO_DEAD_RUN: Rules = &[
        rule(
            When {
                run: &[Run::Dead],
                ..ANY
            },
            Then::Refuse(Reason("run_exists: terminate it first")),
        ),
        rule(ANY, Then::Allow(Mode::Plain)),
    ];
    const fn column(agents: Rules, others: Rules) -> Column<Rules> {
        Column {
            app: others,
            phone: others,
            shell: others,
            agent: agents,
            admin: agents,
            child: agents,
            unnamed: agents,
            auto: others,
        }
    }

    const HOLE: Rules = &[rule(
        When {
            run: &[Run::Live],
            ..ANY
        },
        Then::Allow(Mode::Plain),
    )];
    const SHADOWED: Rules = &[
        rule(ANY, Then::Allow(Mode::Plain)),
        rule(ANY, Then::Refuse(Reason("agent_caller: no"))),
    ];
    const MUTE: Rules = &[rule(ANY, Then::Refuse(Reason(" ")))];

    #[test]
    fn a_sound_row_has_no_complaint_and_each_flaw_has_one() {
        let says = |bad: Vec<String>, what: &str| bad.iter().any(|m| m.contains(what));
        assert!(audit_row("sound", &[Axis::Run], &column(NO_DEAD_RUN, PLAIN)).is_empty());
        assert!(says(
            audit_row("hole", &[Axis::Run], &column(HOLE, PLAIN)),
            "has no rule for"
        ));
        assert!(says(
            audit_row("shadow", &[], &column(SHADOWED, PLAIN)),
            "never the first match"
        ));
        assert!(says(
            audit_row("undeclared", &[], &column(NO_DEAD_RUN, PLAIN)),
            "does not declare"
        ));
        assert!(says(
            audit_row("mute", &[], &column(MUTE, PLAIN)),
            "without words"
        ));
    }

    fn who(caller: Caller) -> Who {
        let session = matches!(caller, Agent | Admin | Child);
        Who {
            caller,
            label: String::new(),
            agent: session.then(|| "a1".to_string()),
            project: session.then(|| "demo".to_string()),
        }
    }

    macro_rules! requests {
        ($($name:ident => $kind:ident),*) => {$(
            #[allow(dead_code)] // only some tests read the request back
            struct $name(String);
            impl Request for $name { const KIND: ActionKind = ActionKind::$kind; }
        )*};
    }
    requests!(Read => DocRead, Done => DocDone, Ask => DocAsk, Open => DocOpen, Close => DocClose,
        Start => SessionStart, Restart => SessionRestart, Remove => SessionRemove,
        End => SessionEnd, Stop => SessionStop, Rename => SessionRename, OrderProbe => ProjectOrder);

    #[test]
    fn documents_follow_what_do_action_did_before() {
        for c in Caller::ALL {
            let (w, f) = (who(c), Facts::of(c));
            let read = decide(&w, &f, Seen::default(), Read("x".into()));
            assert_eq!(
                read.is_err(),
                matches!(c, Agent | Admin | Child | Unnamed),
                "{c:?}"
            );
            if let Err(Reason(say)) = read {
                assert_eq!(
                    say,
                    "agent_caller: only the person opening a document marks it read"
                );
            }
            let done = decide(&w, &f, Seen::default(), Done("x".into()));
            if c == Child {
                assert!(done.is_err());
            } else {
                let done = done.unwrap();
                assert_eq!(done.mode(), Mode::Plain);
                assert_eq!(done.scope(), None);
            }
            for p in [
                decide(&w, &f, Seen::default(), Ask("x".into()))
                    .unwrap()
                    .mode(),
                decide(&w, &f, Seen::default(), Open("x".into()))
                    .unwrap()
                    .mode(),
                decide(&w, &f, Seen::default(), Close("x".into()))
                    .unwrap()
                    .mode(),
            ] {
                assert_eq!(p, Mode::Plain);
            }
        }
    }

    #[test]
    fn sessions_follow_what_do_action_did_before() {
        for c in Caller::ALL {
            let (w, at) = (who(c), |run| Facts {
                run,
                ..Facts::of(c)
            });
            // #218: only a person's door (and the owner's automation) ends a dead run first.
            let people = matches!(c, App | Phone | Auto);
            for run in [Run::Live, Run::Dead, Run::None, Run::Na] {
                if c == Child {
                    for result in [
                        decide(&w, &at(run), Seen::default(), Start("x".into())).map(|p| p.mode()),
                        decide(&w, &at(run), Seen::default(), Remove("x".into())).map(|p| p.mode()),
                        decide(&w, &at(run), Seen::default(), Restart("x".into()))
                            .map(|p| p.mode()),
                        decide(&w, &at(run), Seen::default(), Stop("x".into())).map(|p| p.mode()),
                        decide(&w, &at(run), Seen::default(), Rename("x".into())).map(|p| p.mode()),
                    ] {
                        assert!(
                            matches!(result, Err(Reason(s)) if s.starts_with("nested_harness:")),
                            "{run:?}"
                        );
                    }
                    continue;
                }
                let start = decide(&w, &at(run), Seen::default(), Start("x".into()))
                    .unwrap()
                    .mode();
                let remove = decide(&w, &at(run), Seen::default(), Remove("x".into()))
                    .unwrap()
                    .mode();
                let want = if people && run == Run::Dead {
                    Mode::EndDeadRunFirst
                } else {
                    Mode::Plain
                };
                assert_eq!((start, remove), (want, want), "{c:?} {run:?}");
                // #247: a restart of a session with no run starts it, whoever asks.
                let restart = decide(&w, &at(run), Seen::default(), Restart("x".into()))
                    .unwrap()
                    .mode();
                let want = if run == Run::None {
                    Mode::StartInstead
                } else {
                    Mode::Plain
                };
                assert_eq!(restart, want, "{c:?} {run:?}");
            }
        }
    }

    #[test]
    fn closing_follows_what_do_action_did_before_and_the_admin_column() {
        for c in Caller::ALL {
            for said in [Said::Nothing, Said::Outcome] {
                let f = Facts {
                    said,
                    ..Facts::of(c)
                };
                let r = decide(&who(c), &f, Seen::default(), End("x".into()));
                if c == Child {
                    assert!(
                        matches!(r, Err(Reason(say)) if say.starts_with("nested_harness:")),
                        "{said:?}"
                    );
                    continue;
                }
                // an agent says how it went; a person need not
                if matches!(c, Agent | Admin | Unnamed) && said == Said::Nothing {
                    let Err(Reason(say)) = r else {
                        panic!("{c:?}: closed without an outcome")
                    };
                    assert!(say.starts_with("outcome_required: "), "{c:?}: {say}");
                    continue;
                }
                if c == Unnamed {
                    assert!(matches!(r, Err(Reason(say)) if say.starts_with("context_missing:")));
                    continue;
                }
                let want = match c {
                    App | Phone | Auto => Mode::Decides,
                    Agent => Mode::AnyProject,
                    Admin => Mode::AnyProject,
                    Shell => Mode::Plain,
                    Child | Unnamed => unreachable!("a child or unnamed caller was refused above"),
                };
                assert_eq!(r.unwrap().mode(), want, "{c:?} {said:?}");
            }
        }
    }

    #[test]
    fn the_permit_carries_the_request_and_names_its_action() {
        let p = decide(
            &who(App),
            &Facts::of(App),
            Seen::default(),
            Read("doc-a".into()),
        )
        .unwrap();
        assert_eq!(
            (p.kind(), p.payload().0.as_str()),
            (ActionKind::DocRead, "doc-a")
        );
        assert_eq!(p.into_payload().0, "doc-a");
        let p = decide(
            &who(App),
            &Facts::of(App),
            Seen::default(),
            Close("n".into()),
        )
        .unwrap();
        assert_eq!(p.kind(), ActionKind::DocClose);
    }

    #[test]
    fn a_caller_is_classified_the_way_the_rules_ask_today() {
        let person = |d: &str| Actor::Person { device: d.into() };
        let agent = Actor::Agent { id: "a".into() };
        assert_eq!(Caller::classify(&person("phone:x"), false, false), Phone);
        assert_eq!(Caller::classify(&person("app"), false, true), App);
        assert_eq!(Caller::classify(&agent, false, false), Agent);
        assert_eq!(Caller::classify(&agent, true, false), Admin);
        assert_eq!(Caller::classify(&Actor::Shell, false, false), Shell);
        assert_eq!(Caller::classify(&Actor::Shell, false, true), Unnamed);
        assert_eq!(
            Caller::classify(&Actor::Unbound { id: "a".into() }, true, false),
            Unnamed
        );
        let child = Actor::Child {
            id: "a".into(),
            process: crate::foreground::Child {
                program: "claude",
                pid: 42,
            },
        };
        assert_eq!(
            Caller::classify(&child, true, true),
            Child,
            "a child never inherits admin authority"
        );
        assert_eq!(
            Caller::classify(
                &Actor::Detached {
                    id: "a".into(),
                    process: crate::foreground::Detached {
                        program: "python3".into(),
                        pid: 43,
                        child: None,
                        gateway: false,
                    },
                },
                true,
                true
            ),
            Child,
            "a detached helper has only child authority"
        );
        assert_eq!(
            Caller::classify(&Actor::Auto { rule: "r" }, true, true),
            Auto
        );
    }

    #[test]
    fn cached_bridge_roles_keep_who_policy_and_audit_labels() {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("state"), "/unused/tmux".into()).unwrap();
        let project = core.register_project("example", d.path()).unwrap();
        let agent = core
            .register_agent(
                &project.id,
                "worker",
                d.path(),
                vec!["bash".into()],
                "generic",
            )
            .unwrap();
        let cases = [
            (
                "named agent",
                Actor::Agent {
                    id: agent.id.clone(),
                },
                false,
            ),
            ("stripped-marker agent", Actor::Shell, true),
            ("person shell", Actor::Shell, false),
            ("person app", Actor::Shell, false),
            (
                "unbound",
                Actor::Unbound {
                    id: "missing".into(),
                },
                false,
            ),
            (
                "child",
                Actor::Child {
                    id: agent.id.clone(),
                    process: crate::foreground::Child {
                        program: "codex",
                        pid: 42,
                    },
                },
                false,
            ),
            (
                "detached",
                Actor::Detached {
                    id: agent.id.clone(),
                    process: crate::foreground::Detached {
                        program: "worker".into(),
                        pid: 43,
                        child: None,
                        gateway: false,
                    },
                },
                false,
            ),
            ("automation", Actor::Auto { rule: "fixture" }, false),
        ];
        for (name, entry, in_pane) in cases {
            let cached = entry.clone().at_bridge(in_pane);
            if in_pane {
                assert!(!matches!(cached, Actor::Person { .. }), "{name}");
            }
            for device in ["app", "display-a", "display-b", "phone:fixture", ""] {
                let old = match &entry {
                    Actor::Shell if !in_pane => Actor::Person {
                        device: device.into(),
                    },
                    actor => actor.clone(),
                };
                let before = if matches!(old, Actor::Shell) {
                    Who {
                        caller: Caller::classify(&old, false, in_pane),
                        label: old.label(),
                        agent: None,
                        project: None,
                    }
                } else {
                    Who::from_actor(&core, &old)
                };
                let current = cached.on_device(device.into());
                if in_pane {
                    assert!(!matches!(current, Actor::Person { .. }), "{name}/{device}");
                }
                let after = Who::from_actor(&core, &current);
                assert_eq!(
                    (
                        &before.caller,
                        &before.label,
                        &before.agent,
                        &before.project
                    ),
                    (&after.caller, &after.label, &after.agent, &after.project),
                    "{name}/{device}"
                );
                macro_rules! same_decisions {
                    ($($request:ident),*) => {$(
                        let Row::Cells { axes, .. } = row($request::KIND) else { panic!("moved request") };
                        for f in probes(axes).into_iter().filter(|f| f.caller == before.caller) {
                            let before = decide(&before, &f, Seen::default(), $request("target".into()))
                                .map(|p| (p.mode(), p.scope().map(String::from), p.agent().map(String::from)))
                                .map_err(|r| r.0);
                            let after = decide(&after, &f, Seen::default(), $request("target".into()))
                                .map(|p| (p.mode(), p.scope().map(String::from), p.agent().map(String::from)))
                                .map_err(|r| r.0);
                            assert_eq!(before, after, "{name}/{device}/{f:?}");
                        }
                    )*};
                }
                same_decisions!(
                    Read, Done, Ask, Open, Close, Start, Restart, Remove, End, Stop, Rename,
                    OrderProbe
                );
                for kind in ActionKind::ALL {
                    let by = match row(kind) {
                        Row::Cells { by, .. } | Row::Legacy { by } => by,
                    };
                    for f in probes(&[Axis::Run, Axis::Target, Axis::Said])
                        .into_iter()
                        .filter(|f| f.caller == before.caller)
                    {
                        let decision = |caller| {
                            by.get(caller)
                                .iter()
                                .find(|r| r.when.matches(&f))
                                .map(|r| r.then)
                        };
                        assert_eq!(
                            decision(before.caller),
                            decision(after.caller),
                            "{name}/{device}/{kind:?}/{f:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn every_caller_has_its_own_column() {
        let tagged: Column<Caller> = Column {
            app: App,
            phone: Phone,
            shell: Shell,
            agent: Agent,
            admin: Admin,
            child: Child,
            unnamed: Unnamed,
            auto: Auto,
        };
        for c in Caller::ALL {
            assert_eq!(*tagged.get(c), c);
        }
    }
}
