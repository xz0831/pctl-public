//! The pctl app: what `pctl` alone opens on a terminal: projects and their agents on
//! the left, the project's tabs on top, the cells of the tab in the middle (each an agent's live
//! terminal, a document or a shell), and the mouse for everything (click to open, `+` to add,
//! right-click for actions).
//! Shortcuts come from `keys` and can be changed in a config file. tmux stays behind the app and
//! keeps the agents running; leaving the app stops nothing. With saved machines (`pctl machine
//! add`) the sidebar shows this computer first and each of them after it, and everything works on
//! their agents too, through the bridge on that computer. A tab holds one to four cells (see
//! `layout` and `tabs`); where agents and documents go is decided by `place`.
mod alarm;
mod diagram;
mod doccell;
mod dock;
mod docs;
mod fleet;
mod gallery;
mod gfx;
pub(crate) mod keys;
mod layout;
mod line;
pub(crate) mod live;
mod machines;
mod media;
mod memory;
pub(crate) mod ops;
mod page;
pub mod pdf;
pub(crate) mod picture;
mod place;
/// The name of a project's next shell, for the phone's Exit to shell (`web`).
pub(crate) use place::terminal_name;
mod projects;
mod quips;
mod reading;
mod shared;
mod shown;
mod tabs;
pub(crate) mod term;
#[cfg(target_os = "linux")]
mod x11;

use crate::action::{Action as DoAction, Actor, Kind, Via, do_action};
use crate::clipboard;
use crate::control::Control;
use crate::{
    Core,
    bridge::{self, Screen},
    exe_meta, exe_stamp,
    theme::{Palette, ThemeName},
};
use anyhow::Result;
use bridge::CLIP_PIECE;
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::{
    cursor::Show,
    execute,
    terminal::{
        EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
        supports_keyboard_enhancement,
    },
};
use doccell::DocCell;
use docs::DocRow;
use keys::{ACTIONS, Action, Keymap};
use layout::{Dir, Divider, Side, Tree};
use machines::{ACT_WITHIN, Id, Mach};
use place::Way;
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{self, Write},
    path::PathBuf,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use std::{
    panic,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
};
use tabs::Tabs;

/// A mutex of ours: a thread that panicked holding it left a set that is still fine to use.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// At most one notification per agent in this long.
const NOTICE_EVERY: Duration = Duration::from_secs(10);
/// The status watcher. Each pane from `wrote` is a tracked pane that wrote: its screen is read over
/// the control connection, at most every `status_gap` (each pane has its own), and `poke` asks for
/// a full list when its status is not what it last was (at first: the status the list shows). A draft in the input box
/// is not followed: the app shows it only with a kept tell message, and then every list is full.
pub(crate) fn follow_status(
    control: &Arc<Control>,
    wrote: &mpsc::Receiver<String>,
    poke: &mpsc::Sender<()>,
) {
    let mut last: HashMap<String, String> = HashMap::new();
    // The harness in front of each shell pane when it last wrote.
    let mut in_front: HashMap<String, Option<&'static str>> = HashMap::new();
    // When each pane was last read, and how long until it may be read again.
    let mut read_at: HashMap<String, (Instant, Duration)> = HashMap::new();
    let mut due: HashSet<String> = HashSet::new();
    // After a shell pane wrote, its foreground program is looked at again at these times though it
    // writes nothing more: a program that starts silent (a script, a slow start) is named when it is
    // up, not when it first prints. Per pane: when, and which of `SILENT_LOOKS` that is.
    let mut silent: HashMap<String, (Instant, usize)> = HashMap::new();
    loop {
        let soonest = due
            .iter()
            .filter_map(|p| read_at.get(p))
            .map(|(t, gap)| (*t + *gap).saturating_duration_since(Instant::now()))
            .chain(
                silent
                    .values()
                    .map(|(t, _)| t.saturating_duration_since(Instant::now())),
            )
            .min();
        let first = match soonest {
            Some(wait) => match wrote.recv_timeout(wait) {
                Ok(pane) => Some(pane),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            },
            None => match wrote.recv() {
                Ok(pane) => Some(pane),
                Err(_) => return,
            },
        };
        let wrote_now: Vec<String> = first.into_iter().chain(wrote.try_iter()).collect();
        let now = Instant::now();
        for pane in &wrote_now {
            silent.insert(pane.clone(), (now + SILENT_LOOKS[0], 0));
        }
        due.extend(wrote_now);
        let mut stale = false;
        let looks: Vec<(String, usize)> = silent
            .iter()
            .filter(|(_, (t, _))| *t <= now)
            .map(|(p, (_, i))| (p.clone(), *i))
            .collect();
        for (pane, i) in looks {
            silent.remove(&pane);
            let Some((harness, _)) = control.tracked(&pane) else {
                continue;
            };
            let Some(pid) = control.pane_pid(&pane).filter(|_| harness.is_empty()) else {
                continue;
            };
            let front = crate::foreground::of_pane_now(&pid).map(|f| f.harness);
            if in_front.insert(pane.clone(), front).unwrap_or(None) != front {
                stale = true;
            }
            // Still a bare shell: it may yet be starting something; look a few more times, ever less often.
            if front.is_none() && i + 1 < SILENT_LOOKS.len() {
                silent.insert(pane, (Instant::now() + SILENT_LOOKS[i + 1], i + 1));
            }
        }
        let ready: Vec<String> = due
            .iter()
            .filter(|p| read_at.get(*p).is_none_or(|(t, gap)| now >= *t + *gap))
            .cloned()
            .collect();
        for pane in ready {
            due.remove(&pane);
            let Some((harness, shown)) = control.tracked(&pane) else {
                continue;
            };
            let gap = read_at.get(&pane).map(|(_, gap)| *gap);
            read_at.insert(pane.clone(), (now, STATUS_GAP));
            let Some(Ok((raw, title))) = control.status_frame(&pane) else {
                // Not readable this way: the full list reads it.
                stale = true;
                continue;
            };
            // A shell whose foreground program changed without its status changing (a harness that
            // starts with a banner): tmux names such a program as the shell, so only this sees it.
            if harness.is_empty()
                && let Some(pid) = control.pane_pid(&pane)
            {
                let now = crate::foreground::of_pane_now(&pid).map(|f| f.harness);
                if in_front
                    .insert(pane.clone(), now)
                    .is_some_and(|before| before != now)
                {
                    stale = true;
                }
            }
            // A shell's screen is read by the cues of the agent running in it, if any.
            let live = match in_front.get(&pane) {
                Some(Some(front)) if harness.is_empty() => front,
                _ => harness.as_str(),
            };
            let status = crate::session::screen_status(live, &raw, &title);
            let changed = last
                .insert(pane.clone(), status.to_string())
                .unwrap_or(shown)
                != status;
            read_at.insert(pane, (now, status_gap(gap, changed)));
            stale |= changed;
        }
        // Panes that are no longer followed are forgotten.
        last.retain(|p, _| control.tracked(p).is_some());
        in_front.retain(|p, _| control.tracked(p).is_some());
        silent.retain(|p, _| control.tracked(p).is_some());
        read_at.retain(|p, _| due.contains(p) || last.contains_key(p));
        if stale {
            let _ = poke.send(());
        }
    }
}

/// How often the screen is read: fast while it changes, slower the longer it stays the same.
fn capture_every(quiet: u32) -> Duration {
    Duration::from_millis(match quiet {
        0..=4 => 40,
        5..=19 => 120,
        _ => 250,
    })
}
/// The requests that put an image on another computer's clipboard and then press the key that
/// pastes it: the image in pieces, the set, the key.
fn clip_ops(agent: &str, run: &str, png: &[u8]) -> VecDeque<Value> {
    let mut ops: VecDeque<Value> = png
        .chunks(CLIP_PIECE)
        .enumerate()
        .map(|(seq, piece)| {
            json!({"op": "clip_put", "agent": agent, "run": run, "seq": seq, "data": term::base64(piece)})
        })
        .collect();
    ops.push_back(
        json!({"op": "clip_set", "agent": agent, "run": run, "kind": "png", "bytes": png.len()}),
    );
    ops.push_back(json!({"op": "keys", "agent": agent, "run": run, "keys": [{"literal": false, "key": "C-v"}]}));
    ops
}
/// Typed text waits for the end of a burst of events, but never grows past this many bytes.
const TYPED_MAX: usize = 2048;
/// A paste to another computer travels in one bridge line of at most 1 MiB, escapes included.
const REMOTE_PASTE_MAX: usize = 400_000;
/// A key this soon after a committed Korean letter came in the same read: it ended the composition.
const IME_COMMIT: Duration = Duration::from_millis(100);
/// The keyboard protocol flags this app pushed (`App::sync_keyboard`), popped when it gives the
/// terminal back.
static KEYBOARD_PUSHED: AtomicBool = AtomicBool::new(false);
static EXIT_SIGNAL: AtomicI32 = AtomicI32::new(0);
type PanicHook = dyn Fn(&panic::PanicHookInfo<'_>) + Send + Sync + 'static;

pub(crate) struct TerminalGuard {
    previous_hook: Option<Arc<PanicHook>>,
    signals: Vec<(libc::c_int, libc::sighandler_t)>,
}

extern "C" fn request_exit(signal: libc::c_int) {
    EXIT_SIGNAL.store(signal, Ordering::Relaxed);
}
fn viewer_background(p: &Palette) -> Color {
    // Classic, Mono and a custom theme's "default" keep the terminal profile's colours.
    match (p.bg, p.term_bg) {
        (bg @ Color::Rgb(..), Color::Rgb(..)) => bg,
        _ => Color::Reset,
    }
}
fn write_background(out: &mut impl Write, bg: Color) -> io::Result<()> {
    match bg {
        Color::Rgb(r, g, b) => write!(out, "\x1b]11;#{r:02x}{g:02x}{b:02x}\x1b\\")?,
        _ => out.write_all(b"\x1b]111\x1b\\")?,
    }
    out.flush()
}
fn restore_terminal() {
    gfx::leave();
    // Before leaving the alternate screen: each screen has its own stack of flags.
    if KEYBOARD_PUSHED.swap(false, Ordering::Relaxed) {
        let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
    }
    let _ = write_background(&mut io::stdout(), Color::Reset);
    let _ = disable_raw_mode();
    let _ = execute!(
        io::stdout(),
        DisableBracketedPaste,
        DisableFocusChange,
        DisableMouseCapture,
        LeaveAlternateScreen,
        Show
    );
}

impl TerminalGuard {
    pub(crate) fn enter() -> Result<Self> {
        enable_raw_mode()?;
        if let Err(error) = execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste,
            EnableFocusChange
        ) {
            restore_terminal();
            return Err(error.into());
        }
        let previous_hook: Arc<PanicHook> = Arc::from(panic::take_hook());
        let on_panic = Arc::clone(&previous_hook);
        panic::set_hook(Box::new(move |info| {
            restore_terminal();
            on_panic(info);
        }));
        let mut guard = Self {
            previous_hook: Some(previous_hook),
            signals: vec![],
        };
        EXIT_SIGNAL.store(0, Ordering::Relaxed);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: the handler only stores a lock-free atomic; Drop restores each old handler.
            let previous =
                unsafe { libc::signal(signal, request_exit as *const () as libc::sighandler_t) };
            if previous == libc::SIG_ERR {
                return Err(io::Error::last_os_error().into());
            }
            if signal == libc::SIGHUP && previous == libc::SIG_IGN {
                // SAFETY: restore the inherited disposition returned for this valid signal.
                unsafe { libc::signal(signal, previous) };
                continue;
            }
            guard.signals.push((signal, previous));
        }
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
        for (signal, previous) in self.signals.drain(..) {
            // SAFETY: these are the signal handlers returned by this guard's successful installs.
            unsafe { libc::signal(signal, previous) };
        }
        // set_hook panics if called from an unwinding thread.
        if !std::thread::panicking()
            && let Some(previous) = self.previous_hook.take()
        {
            panic::set_hook(Box::new(move |info| previous(info)));
        }
    }
}

/// How often the app looks whether its program was replaced (a test shortens it).
fn update_check() -> Duration {
    std::env::var("PCTL_UPDATE_CHECK_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map_or(Duration::from_secs(30), Duration::from_secs)
}
/// How long the person must have left the keyboard and mouse alone before an update restarts the app.
const UPDATE_QUIET: Duration = Duration::from_secs(5);

/// While an answer from another computer is on its way, look for it this often.
const SOON: Duration = Duration::from_millis(10);
/// A cell read over a control connection is read at least this often even if its pane wrote
/// nothing (a resize, a new run print nothing).
/// A session whose run ended is dealt with (its dead pane stopped) after this long, so that a
/// restart, which passes through stopped, is not taken for an end.
const ENDED_WAIT: Duration = Duration::from_secs(1);
/// How long an exited shell that is being closed stays out of the stopped fold.
const LEAVING: Duration = Duration::from_secs(10);
const SAFETY: Duration = Duration::from_secs(1);
/// After keys or a wheel tick, a cell read over a control connection is read whenever its pane
/// writes for this long, without the rate floor: a burst's echo can come in several writes.
const FOLLOW_INPUT: Duration = Duration::from_millis(100);
/// Waits shorter than this end on the exact alarm (`alarm::Alarm`), longer ones on a plain timeout.
const EXACT_BELOW: Duration = Duration::from_millis(100);
/// The longest the loop sleeps: lists, reconnects and notices are checked at least this often.
const IDLE: Duration = Duration::from_millis(250);

/// A pane that keeps another size than this app's cell is asked for the cell's size again at most
/// this often (a window that cannot take the size is not tried in a loop).
const REFIT_EVERY: Duration = Duration::from_secs(1);
const ZOOM_REDRAW_WAIT: Duration = Duration::from_millis(150);
/// Saying "this app is the one in use" again is limited to this.
const CLAIM_EVERY: Duration = Duration::from_millis(500);
/// Keep the existing typing wake latency; wheel input does not warm the loop.
const TYPING_WARM: Duration = Duration::from_millis(70);
/// While wheel ticks go to a program (a tick within `WHEEL_STREAM`), draws are at least
/// `WHEEL_FRAME` apart: the program redraws far less often than ticks come (Claude Code ≈ 22/s at
/// 60 ticks/s), and drawing each tick sent its half-finished screens to the terminal (≈ 7× tmux's
/// bytes). A key still draws at once.
const WHEEL_STREAM: Duration = Duration::from_millis(250);
const WHEEL_FRAME: Duration = Duration::from_millis(33);
/// Sessions are read in full at least this often even when nothing reported a change: an agent's
/// program on disk can be updated (`stale`), and a tmux before 3.2 has no subscription to report a
/// pane that ended or was replaced. A test changes it. While a tell message is kept, every pass reads in full,
/// as time alone changes it (see `time_matters`).
pub(crate) fn full_every() -> Duration {
    std::env::var("PCTL_FULL_LIST_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map_or(Duration::from_secs(30), Duration::from_secs)
}
/// A kept tell can change with time alone. An uncertain read also needs another full read:
/// its pane may be silent, so no output event will repair the cached status.
pub(crate) fn time_matters(list: &Value) -> bool {
    list["sessions"].as_array().is_some_and(|sessions| {
        sessions.iter().any(|s| {
            s["tell_queue"].as_u64().is_some_and(|n| n > 0)
                || matches!(s["status"].as_str(), Some("unknown" | "lost"))
        })
    })
}
/// When a shell pane's foreground program is looked at again after its last write (see `follow_status`).
const SILENT_LOOKS: [Duration; 5] = [
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];
/// A pane that writes after a status change has its status read again this soon, as a cell is read.
const STATUS_GAP: Duration = Duration::from_millis(40);
/// A pane that keeps writing with the same status is read at most this rarely: a working agent
/// redraws many times a second, and reading it each time was most of a bridge's CPU. Its turn
/// ending shows within this long.
const STATUS_GAP_MOST: Duration = Duration::from_millis(160);
/// The wait before a pane's next status read: back to `STATUS_GAP` when the last read changed the
/// status, else twice the last wait up to `STATUS_GAP_MOST`. A pane quiet longer than that is read
/// at its first write, so a turn starting still shows at once.
fn status_gap(last: Option<Duration>, changed: bool) -> Duration {
    match last {
        Some(gap) if !changed => (gap * 2).min(STATUS_GAP_MOST),
        _ => STATUS_GAP,
    }
}
/// The input thread's look for more input: it does not wait. It waited 1 ms, a `select` timeout,
/// which macOS stretched to ~8 ms per key for an app it counts as background. crossterm's /dev/tty
/// reader answers a zero look from what it handed out already, not from the keys still in its own
/// buffer; those come at once from the next `poll`, and the loop takes everything waiting in one
/// pass, so fast typing is still one tmux call.
const BUFFERED: Duration = Duration::ZERO;

/// Sleep until a wake or deadline, keeping the existing bounded warm wait for typing.
fn wait_for(
    rx: &mpsc::Receiver<Wake>,
    wait: Duration,
    typing_until: Option<Instant>,
    alarm: Option<&alarm::Alarm>,
) -> Result<Option<Wake>, mpsc::RecvTimeoutError> {
    let end = Instant::now() + wait;
    let looking = typing_until.unwrap_or_else(Instant::now).min(end);
    while Instant::now() < looking {
        match rx.try_recv() {
            Ok(w) => return Ok(Some(w)),
            Err(mpsc::TryRecvError::Disconnected) => {
                return Err(mpsc::RecvTimeoutError::Disconnected);
            }
            Err(mpsc::TryRecvError::Empty) => std::hint::spin_loop(),
        }
    }
    // A short wait (a cell's next read) comes from the alarm as `Tick`, and the timed wait only
    // backs it up. A long one (nothing due, `IDLE`) may be late: nobody waits for it.
    let backstop = match alarm {
        Some(alarm) if wait < EXACT_BELOW => {
            alarm.set(end);
            Duration::from_millis(250)
        }
        _ => Duration::ZERO,
    };
    match rx.recv_timeout(end.saturating_duration_since(Instant::now()) + backstop) {
        Ok(Wake::Tick) | Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
        Ok(w) => Ok(Some(w)),
        Err(e) => Err(e),
    }
}

struct PendingInput {
    agent: Agent,
    keys: Vec<(bool, String)>,
    typing: bool,
}
/// What the person did, written down for other programs to read.
#[derive(Clone, Debug, PartialEq)]
enum Note {
    /// This app (its id) is the one in use.
    Active(String, bool),
}
/// Repeated active-app claims waiting for the recorder need only one write.
fn distinct(asked: impl IntoIterator<Item = Note>) -> Vec<Note> {
    let mut out: Vec<Note> = vec![];
    for n in asked {
        if !out.contains(&n) {
            out.push(n);
        }
    }
    out
}
/// Writes active-app claims off the input path.
struct Recorder {
    ask: mpsc::Sender<Note>,
    done: mpsc::Receiver<()>,
}
impl Recorder {
    fn start(core: Core) -> Self {
        let (ask, asked) = mpsc::channel::<Note>();
        let (end, done) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(first) = asked.recv() {
                for note in distinct(std::iter::once(first).chain(asked.try_iter())) {
                    match note {
                        Note::Active(id, graphics) => {
                            let _ = core.set_app_active(&id, Some(graphics), "", false);
                        }
                    }
                }
            }
            let _ = end.send(());
        });
        Recorder { ask, done }
    }
    /// Let pending active-app claims finish, waiting at most a second on exit.
    fn finish(self) {
        drop(self.ask);
        let _ = self.done.recv_timeout(Duration::from_secs(1));
    }
}

/// What wakes the app's loop.
enum Wake {
    Input(io::Result<Vec<Event>>),
    /// Pushed screens came in from another computer.
    Push,
    /// An answer or a list came in.
    Answer,
    /// The deadline the loop asked the alarm for has come (only macOS has the alarm).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Tick,
    /// A line for the status bar from a background job.
    Notice(String),
}

#[derive(Clone, Debug)]
struct Agent {
    /// "" is this computer.
    machine: String,
    name: String,
    /// Its registration id ("" until listed): a name can be used again by a new session.
    agent_id: String,
    project: String,
    status: String,
    /// `claude`, `codex`, `opencode` or "" (how its screen is read).
    harness: String,
    stale: bool,
    pane: Option<String>,
    run: Option<String>,
    /// Tell messages held for a decision or the person composing.
    queued: usize,
    typing: bool,
    mixed: bool,
    stalled: bool,
    /// Started with more context used than `[context] start_budget_percent`.
    over_budget: bool,
    /// Seconds since its screen last printed (0 when unknown).
    quiet: u64,
    /// The reader of a document (`pctl view`), not an agent: shown in its cell only.
    viewer: bool,
    main: Option<bool>,
    main_target: Option<(String, String)>,
    /// The folder it runs in (a worktree session's own).
    cwd: String,
    /// While its harness updates itself at the first start: `codex 0.162.1 → 0.163.0`.
    update: Option<String>,
}
impl Agent {
    /// Its run is over: stopped, or the program quit and left a dead pane.
    fn ended(&self) -> bool {
        matches!(self.status.as_str(), "stopped" | "exited")
    }
    fn running(&self) -> bool {
        self.pane.is_some() && !matches!(self.status.as_str(), "stopped" | "lost")
    }
    fn id(&self) -> Id {
        Id::new(&self.machine, &self.name)
    }
    fn project_id(&self) -> Id {
        Id::new(&self.machine, &self.project)
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Hit {
    Machine(String),
    Memory(String),
    Project(Id),
    Agent(Id),
    /// A document row: the computer and the document's ID.
    Doc(Id),
    /// The `○ N stopped` row of a project.
    Stopped(Id),
    /// A tab of the project on screen.
    Tab(usize),
    RemoveProject(Id),
    NewTab(Id),
    /// The shell button of an empty body: a shell where the person is, not a tab.
    NewShell(Id),
    NewProject,
    ManageProjects,
    /// A cell's terminal area.
    Pane(u32),
    BrowseDoc(u32),
    /// A cell's title row.
    Title(u32),
    Divider(Divider),
    Theme,
    Help,
    Detach,
    /// The card's Restart.
    Start(Id),
    /// The card's Exit to shell.
    ExitShell(Id),
    SidebarEdge,
    /// The "more" line at the top (true) or bottom of a sidebar that does not fit.
    SideMore(bool),
    Menu(usize, usize),
    /// The mark at the start of a menu row that has one (`menu_mark`): a project's [●] in Manage
    /// projects.
    MenuMark(usize, usize),
    MenuFrame,
    /// The × at the end of a cell's title row.
    CloseCell(u32),
    /// The ▾ left of it: the cell's menu.
    CellMenu(u32),
    /// A form field's row: the field, the column its text starts at, the columns scrolled past.
    Field(usize, u16, usize),
    /// The tab name's text in Rename tab: the column it starts at, the columns scrolled past.
    RenameText(u16, usize),
    Choice(usize, usize),
    Submit,
    Cancel,
    /// A new project's form: pick the folder from a list.
    Browse,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ItemAct {
    Open,
    Browser,
    /// Work in the page in its cell (a browser of its own takes clicks and keys until Esc).
    Live,
}

#[derive(Clone, Debug)]
enum Act {
    /// An action on the item of the card in use.
    Item(ItemAct),
    Projects,
    ProjectsBack,
    ProjectResult,
    ProjectDetails(Id),
    ProjectRecheck(Id),
    /// The project's documents: a reader cell with the Shown list.
    Documents(Id),
    ProjectVisibility(Id),
    /// A row of Manage projects: it opens the project's details; its mark shows or hides it.
    ProjectRow(Id),
    /// Show or hide the project in the sidebar from its mark; the menu stays open.
    ProjectToggle(Id),
    /// Hide the project from the sidebar (its menu): nothing else opens.
    HideProject(Id),
    ProjectOrder(Id, Option<String>, bool),
    ProjectRoot(Id),
    StopProject(Id),
    StopProjectRuns(Id, Vec<(String, String)>),
    SetMain(Id, String, String),
    Restart(Id),
    /// The agent and the run shown when Stop was asked.
    Stop(Id, Option<String>),
    Start(Id, bool),
    Remove(Id),
    /// End the session for good: stop its run (the one seen) and take it off the list.
    End(Id, Option<String>),
    RenameTab(usize),
    /// Ask for a project's / a session's new name (None), or rename it (Some).
    RenameProject(Id, Option<String>),
    RenameSession(Id, Option<String>),
    /// A new project on this computer ("") or another.
    NewProjectOn(String),
    /// The folder list of a new project's form: list this folder / take it.
    FolderOpen(String),
    FolderUse(String),
    /// Ask whether to remove the project (None), or remove it, with the sessions the question
    /// counted (Some).
    RemoveProject(Id, Option<Vec<String>>),
    /// The project.
    NewTab(Id),
    Theme(ThemeName),
    Custom(String),
    Reconnect(String),
    /// A command on the focused cell, from the agent menu.
    Cell(Action),
    /// Show the agent in the focused cell / in a new cell right of it, whatever its project.
    ShowHere(Id),
    ShowBeside(Id),
    /// Pin or unpin a tab of the project on screen / take it off the bar.
    PinTab(usize),
    TidyWorkers,
    CloseTab(usize),
    DocumentBrowser(Id),
    MemoryOpen(u32, String),
    /// Take the document off the lists (the computer and the document's ID).
    DocDone(Id),
}

struct Field {
    label: &'static str,
    value: String,
    /// The cursor in `value` (`line`).
    at: usize,
    choices: &'static [&'static str],
    hint: &'static str,
}
struct Form {
    request: String,
    root: Option<Id>,
    fields: Vec<Field>,
    focus: usize,
    error: String,
    /// The project the form's name and folder already name; told once, the next Enter shows it.
    existing: Option<Id>,
    /// Sent to another computer and not answered yet.
    busy: bool,
    /// A rename form: the act that asked for it, done with the name typed.
    rename: Option<Act>,
    /// A new project's form: the computer that will hold it ("" this one).
    on: String,
}
enum Modal {
    WebQr(std::result::Result<crate::web::qr::Login, String>),
    Form(Box<Form>),
    Menu {
        title: String,
        items: Vec<(String, Act)>,
        x: u16,
        y: u16,
        sel: usize,
    },
    Confirm {
        scroll: u16,
        text: String,
        button: &'static str,
        act: Act,
    },
    Help,
    /// A tab's new name being typed: the tab's id, the text, whether the first key replaces it, and
    /// the shared layout's sequence when the box opened (what the person had seen).
    Rename {
        tab: String,
        text: String,
        /// The cursor in `text` (`line`).
        at: usize,
        fresh: bool,
        seen: u64,
    },
}

struct RemoteBuffer {
    rows: Vec<term::Row>,
    above: usize,
    scroll: usize,
    size: (u16, u16),
    generation: u64,
}

impl RemoteBuffer {
    fn window(&self, scroll: usize, size: (u16, u16)) -> Option<&[term::Row]> {
        if self.size != size {
            return None;
        }
        let top = self.above.checked_add(self.scroll)?.checked_sub(scroll)?;
        self.rows.get(top..top.checked_add(usize::from(size.1))?)
    }
}

#[derive(Default)]
struct View {
    /// The computer and pane the rows below were read from.
    owner: (String, String),
    run: Option<String>,
    rows: Vec<term::Row>,
    cursor: Option<(u16, u16)>,
    size: (u16, u16),
    /// The size this app last asked tmux for; asked again when the cell changes, or when the pane
    /// has another size (see `refit_at`) and this is the active app.
    asked: (u16, u16),
    scroll: usize,
    history: usize,
    /// The program in the pane is full-screen; `mouse`/`sgr`: it reads the mouse (SGR encoding).
    alt: bool,
    mouse: bool,
    sgr: bool,
    next: Option<Instant>,
    /// The last screen read; an equal one needs no parsing and no redraw.
    last: Option<Screen>,
    buffer: Option<RemoteBuffer>,
    /// Captures in a row that found the screen unchanged.
    quiet: u32,
    /// When keys or a wheel tick last went into the cell's program: its answer is read at once.
    input_at: Option<Instant>,
    /// The one screen request to another computer in flight.
    pending: Option<mpsc::Receiver<Result<Value>>>,
    /// For a pane read over a control connection: the next read even when nothing wrote.
    safety: Option<Instant>,
    /// No sooner than this the window is asked for the cell's size again, if it drifted.
    refit_at: Option<Instant>,
}

/// One cell of the terminal area: the agent it shows and everything it keeps about the screen.
struct Pane {
    agent: Option<Id>,
    /// A document the app draws itself, in place of an agent's screen.
    doc: Option<DocCell>,
    view: View,
    painted: Option<reading::Painted>,
    reading: Option<reading::Reading>,
    /// Where it is drawn, with its title row, and without it.
    outer: Rect,
    inner: Rect,
    /// When an agent or document last took this cell (a counter): the oldest worker makes room.
    placed: u64,
    auto_placed: bool,
    /// Names the cell in the shared layout, the same on every device.
    cid: String,
    /// A document the shared layout puts here that this app has not listed yet.
    want_doc: Option<Id>,
    /// The card of one page or picture.
    card: Option<Id>,
}

impl Default for Pane {
    fn default() -> Self {
        Self {
            agent: None,
            doc: None,
            view: View::default(),
            painted: None,
            reading: None,
            outer: Rect::default(),
            inner: Rect::default(),
            placed: 0,
            auto_placed: false,
            cid: crate::id(),
            want_doc: None,
            card: None,
        }
    }
}

impl View {
    /// How far back the view can go in a cell `height` rows tall: the history, and the rows of a
    /// taller pane that sit above what the cell shows live.
    fn max_scroll(&self, height: u16) -> usize {
        self.history + self.size.1.saturating_sub(height) as usize
    }
}

struct Update {
    machine: String,
    agents: std::result::Result<Vec<Value>, String>,
    projects: Vec<(String, String)>,
    project_ids: HashMap<String, String>,
    project_ordered: bool,
    gone_projects: HashSet<String>,
    connected: bool,
    /// None: the list failed, so the documents shown stay as they were.
    docs: Option<Vec<DocRow>>,
    /// The documents taken off the lists (for the gallery).
    done_docs: Option<Vec<DocRow>>,
    /// What agents asked for with `pctl place`.
    places: Vec<crate::place::Request>,
    /// The sequence of each project's shared layout on that computer.
    layouts: HashMap<String, u64>,
    /// Where the people of the apps running on that computer are: (app, project, cell).
    foci: Vec<(String, String, String)>,
    /// That computer's load (`machine::host_load`), for its row.
    load: Value,
}
impl Update {
    /// From a `list` answer (`bridge::list`, here or over the bridge).
    fn from_list(machine: &str, answer: Result<Value>) -> Update {
        let list = answer.and_then(|v| {
            if v["ok"] == json!(false) {
                anyhow::bail!("{}", v["error"].as_str().unwrap_or("list failed"));
            }
            Ok(v)
        });
        match list {
            Ok(v) => Update {
                machine: machine.into(),
                agents: match v["error"].as_str() {
                    Some(e) => Err(e.to_string()),
                    None => Ok(v["sessions"].as_array().cloned().unwrap_or_default()),
                },
                projects: v["projects"]
                    .as_array()
                    .map(|ps| {
                        ps.iter()
                            .map(|p| {
                                (
                                    p["name"].as_str().unwrap_or_default().to_string(),
                                    p["root"].as_str().unwrap_or_default().to_string(),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                project_ids: v["projects"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| Some((p["name"].as_str()?.into(), p["id"].as_str()?.into())))
                    .collect(),
                project_ordered: v["project_ordered"] == true,
                gone_projects: v["projects"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|p| p["gone"] == true)
                    .filter_map(|p| p["name"].as_str().map(String::from))
                    .collect(),
                connected: v["connected"].as_bool().unwrap_or(false),
                docs: Some(docs::parse(machine, &v)),
                done_docs: v
                    .get("docs_done")
                    .is_some()
                    .then(|| docs::parse_done(machine, &v)),
                places: serde_json::from_value(v["places"].clone()).unwrap_or_default(),
                layouts: serde_json::from_value(v["layouts"].clone()).unwrap_or_default(),
                foci: v["foci"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|f| {
                        Some((
                            f["app"].as_str()?.to_string(),
                            f["project"].as_str()?.to_string(),
                            f["cell"].as_str()?.to_string(),
                        ))
                    })
                    .collect(),
                load: v["load"].clone(),
            },
            Err(e) => Update {
                machine: machine.into(),
                agents: Err(format!("{e:#}")),
                projects: vec![],
                project_ids: HashMap::new(),
                project_ordered: false,
                gone_projects: HashSet::new(),
                connected: false,
                docs: None,
                done_docs: None,
                places: vec![],
                layouts: HashMap::new(),
                foci: vec![],
                load: Value::Null,
            },
        }
    }
}

/// Rows of the sidebar, for drawing and for keyboard moves.
#[derive(Clone, Debug, PartialEq)]
enum SideRow {
    MachineRule,
    ProjectRule,
    Machine(String),
    Memory(String),
    /// A muted line under a machine: no server here, or why it is down.
    Note(String),
    Project(Id),
    Agent(Id),
    /// A document of the project: the computer and the document's ID.
    Doc(Id),
    /// The project's stopped sessions folded into one row: how many.
    Stopped(Id, usize),
    /// A project with no main here: the main of the same project on another computer.
    MainAt(Id),
    Remove(Id),
}

impl SideRow {
    fn selectable(&self) -> bool {
        !matches!(self, Self::MachineRule | Self::ProjectRule | Self::Note(_))
    }
}

/// An unread document (`docs[i]`) stays in the sidebar while it is its session's newest one
/// and less than a day old (`now`, seconds); the Gallery keeps the others, still `new`. `shown` is
/// whole seconds: within one second the later record is the newer (the list keeps record order
/// among equal times).
fn unread_in_sidebar(i: usize, docs: &[DocRow], now: u64) -> bool {
    let d = &docs[i];
    d.new
        && now.saturating_sub(d.shown) < 24 * 3600
        && !docs.iter().enumerate().any(|(j, o)| {
            (&o.machine, &o.project, &o.by) == (&d.machine, &d.project, &d.by)
                && (o.shown, j) > (d.shown, i)
        })
}

/// The sidebar's `len` rows in `cap` lines from row `off`: the first row shown (kept in range),
/// how many rows, and how many are hidden above and below. A "more" line takes a line of its own.
fn side_window(len: usize, cap: usize, off: usize) -> (usize, usize, usize, usize) {
    if len <= cap || cap < 3 {
        return (0, len.min(cap), 0, len - len.min(cap));
    }
    let off = off.min(len - cap + 1);
    let mut shown = cap - usize::from(off > 0);
    if off + shown < len {
        shown -= 1;
    }
    (off, shown, off, len - off - shown)
}
/// The first row to show so that row `i` is on screen, scrolling as little as possible.
fn reveal(len: usize, cap: usize, off: usize, i: usize) -> usize {
    let mut off = side_window(len, cap, off).0;
    if i < off {
        return i;
    }
    loop {
        let (o, shown, ..) = side_window(len, cap, off);
        if i < o + shown || o + shown >= len {
            return o;
        }
        off = o + 1;
    }
}

/// The local clipboard's image, read on a thread of its own.
type ClipRead = mpsc::Receiver<Result<Option<Vec<u8>>>>;

/// What an answer from another computer was for.
enum Task {
    /// Typed keys, or a paste, for this agent.
    FocusMain(u32, Id, String),
    ProjectInfo(Id, String, Option<(u16, u16, usize)>),
    ProjectRoot(Id, String),
    Keys(Agent),
    Paste(Agent),
    /// An image on its way to the clipboard of the agent's computer: the requests still to send
    /// (pieces, the set, then the key that pastes) and its size in KB.
    Image {
        agent: Agent,
        rest: VecDeque<Value>,
        kb: usize,
    },
    /// The folders of a new project's folder on another computer.
    Folders(String),
    /// The address of a document on the listener of the computer that holds it.
    Browser(String),
    /// An HTML page of another computer and the files it names, to open in Chrome here.
    Page(Id),
    /// An action; on success say `ok` and then do `then`.
    Act {
        machine: String,
        ok: String,
        then: Then,
    },
}
/// What follows a successful action.
enum Then {
    Nothing,
    ProjectOrder,
    /// A shell the app started in the project's folder: it fills the cell made for it, when
    /// that cell is still empty.
    Terminal(Id, String, Option<u32>),
    /// The card's Exit to shell, a shell in the ended session's folder: it takes the cell of that
    /// session (project, shell, cell, the session), unless something else is there since.
    Bash(Id, String, u32, Id),
    /// A file the app cannot draw (PDF, Office): its reader program is running, put it in a cell.
    Doc(DocRow),
    /// The same, because an agent asked for it beside itself.
    Beside(DocRow),
    /// The same, because the person picked a document tab.
    DocTab(DocRow),
    ProjectStop(Id, Vec<(String, String)>),
    /// A project added on another computer: show it.
    ProjectAdded(Id),
    /// A project renamed (old, new): the app follows it when it was on screen.
    ProjectRenamed(Id, Id),
}

struct App {
    actor: Actor,
    pal: Palette,
    theme: ThemeName,
    /// A theme file of the person's own (`pctl theme --new`), when one is picked.
    custom: Option<String>,
    customs: Vec<crate::theme::custom::Custom>,
    keys: Keymap,
    /// This computer first, then the enabled saved machines in file order.
    machines: Vec<Mach>,
    agents: Vec<Agent>,
    /// The documents of every computer, newest first within a computer.
    docs: Vec<DocRow>,
    /// The ones taken off the lists, which only the gallery shows.
    done_docs: Vec<DocRow>,
    project: Option<Id>,
    collapsed: HashSet<Id>,
    /// Projects whose stopped sessions are listed one by one (their `○ N stopped` row clicked).
    open_stopped: HashSet<Id>,
    projects: projects::Preferences,
    project_check: Option<String>,
    project_result: Option<(Id, String)>,
    collapsed_machines: HashSet<String>,
    sidebar: bool,
    sidebar_w: u16,
    in_sidebar: bool,
    side_sel: usize,
    /// The first sidebar row shown, how far it can go, the room it was drawn in, and what the
    /// last draw saw (keyboard row, current agent) so a change brings its row into view.
    side_off: usize,
    side_max: usize,
    side_area: Rect,
    side_seen: (bool, usize, Option<Id>),
    /// Every cell there is, by number; the tabs hold the numbers.
    panes: HashMap<u32, Pane>,
    next_pane: u32,
    /// The tabs of each project, shown or not.
    tabs: HashMap<Id, Tabs>,
    /// What an older file knew of a project (the agent it showed, its cells), until the project's
    /// agents are listed and its tabs can be made from them.
    legacy: HashMap<Id, (Option<String>, Option<Tree<u32>>)>,
    /// The cells of a screen with no project: one empty cell.
    blank: Tree<u32>,
    /// Counts the times a cell was given something, see `Pane::placed`.
    stamps: u64,
    /// A divider being dragged, and whether it moved.
    dragging: Option<(Divider, bool)>,
    dock: Option<dock::Dock>,
    modal: Option<Modal>,
    menu_parents: Vec<Modal>,
    prefix: bool,
    /// The keyboard protocol is on (keys are commands), the keys pressed under it whose release
    /// has not come, and whether an input method holds a Korean letter it will commit as text.
    kitty: bool,
    keyboard_supported: bool,
    keys_down: Vec<KeyCode>,
    ime_held: bool,
    /// A committed Korean letter was a command just now: the key that committed it may follow.
    ime_commit: Option<Instant>,
    notice: String,
    notice_at: Instant,
    hits: Vec<(Rect, Hit)>,
    term: Rect,
    zoom_until: Option<Instant>,
    drag: bool,
    quit: bool,
    refresh: Option<mpsc::Sender<()>>,
    /// Agents added here that a refresh started earlier may not list yet.
    fresh: HashMap<Id, (Agent, Instant)>,
    /// Panes whose window this app resized; a window with a client attached stays manual.
    touched: HashSet<String>,
    /// This app's name in the `app-active` record of each computer, and when it last wrote it.
    id: String,
    claimed: Instant,
    /// The last left click, to tell a double-click.
    last_click: Option<(Instant, Hit)>,
    /// What a first click on a project or agent row changed (the project on screen; for a project,
    /// whether it was folded), to put back when it turns out to be the first half of a double-click.
    click_undo: Option<(Hit, Option<Id>, bool)>,
    /// The cell a left press began in when that cell already had the focus: if the button comes up
    /// in the same place, the click goes to the program there (see `click_through`).
    press: Option<u32>,
    /// The last left click in a cell: when, which cell, where, and how many in a row (1 to 3).
    clicks: Option<(Instant, u32, reading::Cell, u8)>,
    /// The selection was a word or a row picked by a double or triple click: copy it on release.
    picked: bool,
    /// The selection in a cell: which one, where the drag began and where it is now.
    sel: Option<(u32, reading::Cell, reading::Cell)>,
    pane_gesture: Option<reading::Gesture>,
    pane_hover: Option<u32>,
    /// When each agent was last announced, for the 10-second limit.
    notified: HashMap<Id, Instant>,
    /// The same for documents, keyed by computer and document.
    doc_notified: HashMap<Id, Instant>,
    /// Document readers whose cell went, to be ended.
    ending: Vec<Id>,
    /// Readers of earlier apps already asked to end.
    old_readers: HashSet<Id>,
    /// Where the person was in each document (reader's anchor), for when it is shown again.
    read_at: HashMap<Id, (u64, mdv::reader::Position)>,
    /// Whether the person wants the folder list in the reader cell of a document (this device only).
    folders_at: HashMap<Id, Option<mdv::view::List>>,
    /// A new project's form set aside while the person picks its folder from a list.
    folder_form: Option<Box<Form>>,
    /// The harness a person started in a shell session, by session (from the list answer).
    foreground: HashMap<Id, String>,
    /// The `open_seq` of each document seen, so an ask to open is acted on once.
    open_seen: HashMap<Id, u64>,
    /// Documents an agent asked to open, started in the loop (it needs the core).
    asked: Vec<DocRow>,
    /// The shared layout of each project: what this app knows of the owner's document, the
    /// sequence the last list showed, and computers whose pctl does not have the ops yet.
    shared: HashMap<Id, shared::Shared>,
    /// When each agent that appeared while the app ran was first listed.
    appeared: HashMap<Id, Instant>,
    /// This computer's observer arranges its projects' layouts itself (`layouts::Arranger`), so
    /// this app does not place their sessions (set by `run`; tests place in the app).
    arranges_here: bool,
    /// The older apps (`old:<address>`) this app has said change a project's layout.
    older_seen: HashSet<String>,
    /// The machines the person's other computers use, asked for and added here (`fleet`).
    fleet: fleet::Fleet,
    /// Wakes the loop for a line from any computer's bridge; a machine added while running gets it.
    machine_waker: Option<Arc<dyn Fn(bool) + Send + Sync>>,
    /// When each session (not a main) was first listed as stopped, for `release_stopped`.
    stopped_since: HashMap<Id, Instant>,
    /// Shells whose program quit (`exit`) and that this app is closing: they are not folded into
    /// `○ N stopped` meanwhile, they are about to go.
    leaving: HashMap<Id, Instant>,
    /// Since when an agent of a project has been in `placed` but in no cell nor `closed`.
    lost_seen: HashMap<(Id, Id), Instant>,
    /// Sessions whose run just ended (seen running in the list before), to be dealt with in the
    /// loop, and since when.
    ended_runs: HashMap<Id, Instant>,
    /// When a wheel tick last went to a program in a cell (`WHEEL_STREAM`).
    wheel_at: Option<Instant>,
    wheel_frame: Duration,
    /// The project on screen when the Memory view was opened: it comes back when the notes close.
    memory_from: Option<Id>,
    /// Sessions that are not running whose cell the person closed: they leave the list.
    removing: Vec<Id>,
    /// The agents of a project that had a cell when its tabs were last settled or adopted: one
    /// that has none now, and that no document took away, was taken out by the person.
    had_cells: HashMap<Id, HashSet<String>>,
    /// This run's name for the apps' records of where each person is, what the other apps said on
    /// each computer, and what this one last said (computer, project, tab, cell).
    app_id: String,
    foci: HashMap<String, Vec<(String, String, String)>>,
    focus_sent: Option<(String, String, String, String)>,
    layout_seen: HashMap<Id, u64>,
    layout_off: HashMap<String, Instant>,
    /// The last `pctl place` request seen on each computer, so each is acted on once.
    place_seen: HashMap<String, u64>,
    /// Requests to place a worker, with the computer they came from.
    placing: Vec<(String, crate::place::Request)>,
    /// The cell opened beside an agent for its documents.
    beside: HashMap<Id, u32>,
    /// Documents whose cell the person focused while they were new: marked read in the loop.
    reads: Vec<Id>,
    /// Keys typed in the events just read, for the agent they were typed to: text to send with
    /// `-l` (true) or a key name. They go out as one tmux call, see `flush_typed`.
    typed: Option<PendingInput>,
    /// Requests to other computers whose answer is still to come.
    tasks: Vec<(mpsc::Receiver<Result<Value>>, Task)>,
    typing_until: Option<Instant>,
    /// The local clipboard being read for this agent, on a thread of its own.
    reading: Option<(Agent, ClipRead)>,
    /// This program's file as it was at start (size, modified time), looked at now and then: an
    /// install replaces it, and the person should know the running app is the old one.
    exe: Option<(PathBuf, u64, std::time::SystemTime)>,
    exe_checked: Instant,
    /// This program as started (its path and argv), to start itself again in place after an update.
    start: Option<(PathBuf, Vec<std::ffi::OsString>)>,
    /// The last key, click or paste, so an update waits until the person has paused.
    last_input: Instant,
    /// Starting again failed once: the notice stays and it is not tried again.
    restart_failed: bool,
    /// What the terminal draws itself and what is on screen of it (pictures in cells).
    gfx: gfx::Graphics,
    /// `[page] live = true`: a click on a drawn page works in it (a browser of its own). Off (the
    /// default), a click only focuses the cell; the cell menu's Use the page here still does it.
    page_live: bool,
    /// The pictures read for the cards on screen, and where this frame wants them.
    pics: HashMap<gfx::MediaKey, gfx::Held>,
    want_pics: Vec<gfx::Want>,
    /// The picture area (columns, rows) a page card was drawn in last: what its render is sized for.
    page_area: HashMap<gfx::MediaKey, (u16, u16)>,
    seen_pics: HashSet<gfx::MediaKey>,
    /// The pictures of the diagrams in document cells.
    diagrams: diagram::Diagrams,
    /// The page the person works in (one at a time), and where each page cell's picture was drawn
    /// this frame (what a click in it means).
    live: Option<live::Live>,
    page_at: HashMap<u32, Rect>,
    /// app-view.json as last written, and when the layout was last looked at for a change.
    view_saved: String,
    /// This app's own part of it (`view_json`) as last written: unchanged, nothing is read or written.
    view_mine: String,
    /// When `appearance.json` was last looked at.
    theme_checked: Instant,
    dark: bool,
    appearance: Option<mpsc::Receiver<bool>>,
    view_checked: Instant,
    updated: bool,
    /// Control connections to this computer's tmux: its panes tell us when they write.
    control: Option<Arc<Control>>,
    /// Local panes that wrote since their last read.
    wrote: Arc<Mutex<HashSet<String>>>,
    /// Every local session's status changes reach the app over control mode, so the observer
    /// need not read every screen on its timer.
    covered: Arc<AtomicBool>,
    /// Records active-app claims off the input path.
    recorder: Option<Recorder>,
}

/// Write a complete escape sequence (a clipboard write, a notification) to the same terminal the
/// drawing goes to. Called between frames, so it cannot corrupt a half-written one.
fn write_out(sequence: &str) {
    let mut out = io::stdout();
    let _ = out.write_all(sequence.as_bytes());
    let _ = out.flush();
}

/// What one wheel notch at pane cell (`col`, `row`) types into a full-screen program: an SGR mouse
/// wheel event where it reads the mouse that way, three arrow keys where it does not read the mouse.
/// shortcut: the legacy X10 mouse encoding gets nothing (it needs raw bytes over 127); every agent
/// seen so far asks for SGR.
fn wheel_input(up: bool, col: u16, row: u16, mouse: bool, sgr: bool) -> Vec<(bool, String)> {
    match (mouse, sgr) {
        (true, true) => {
            let button = if up { 64 } else { 65 };
            vec![(true, format!("\x1b[<{button};{};{}M", col + 1, row + 1))]
        }
        (true, false) => vec![],
        (false, _) => vec![(false, if up { "Up" } else { "Down" }.to_string()); 3],
    }
}

/// A left click at pane cell (`col`, `row`) as an SGR mouse press and release.
fn click_input(col: u16, row: u16) -> String {
    format!("\x1b[<0;{c};{r}M\x1b[<0;{c};{r}m", c = col + 1, r = row + 1)
}

/// The view cell a mouse position points at: `skip` is how many of the pane's own rows the view
/// holds above the first drawn one (a taller pane shows its bottom rows, scrolled back the older).
fn view_cell(term: Rect, skip: u16, rows: usize, column: u16, row: u16) -> term::Cell {
    let col = column
        .saturating_sub(term.x)
        .min(term.width.saturating_sub(1));
    let r = row.saturating_sub(term.y) as usize + skip as usize;
    (r.min(rows.saturating_sub(1)) as u16, col)
}

/// Width of the × at the end of a cell's title row.
const CLOSE_W: u16 = 3;
/// A finished worker quiet this long gets `zz3h` in the sidebar.
const IDLE_MARK_SECS: u64 = 3600;
/// A finished worker nobody closed: how long it has been quiet (` zz3h`). Not the main, not a reader.
fn idle_mark(a: &Agent) -> String {
    let worker = !a.viewer && a.main != Some(true);
    if worker && a.status == "idle" && a.quiet >= IDLE_MARK_SECS {
        format!(" zz{}", gallery::ago(a.quiet, 0))
    } else {
        String::new()
    }
}
/// The ▾ left of the ×: the cell's menu in one click.
const MENU_W: u16 = 3;

/// A document's title as a tab's name.
fn tab_label(title: &str) -> String {
    title.chars().take(20).collect()
}

/// The agent name as it goes into an escape sequence: no control characters, no `;`.
fn sanitize(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_control() && *c != ';')
        .collect()
}

/// The notice text for one agent: `done` when it went idle, `needs you` when it is blocked.
fn notice_body(name: &str, text: &str) -> String {
    format!("{}: {text}", sanitize(name))
}

/// The OSC 777 notification for one agent, with a bell when it is blocked.
fn notice_sequence(name: &str, text: &str, bell: bool) -> String {
    let mut s = format!("\x1b]777;notify;pctl;{}\x07", notice_body(name, text));
    if bell {
        s.push('\x07');
    }
    s
}

/// At most one notice per agent per `NOTICE_EVERY`.
fn may_notify(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|t| now.duration_since(t) >= NOTICE_EVERY)
}

/// The notifications for states this app watched change: an agent it saw `working` that is now
/// idle or blocked, never one it sees for the first time and never the one on screen.
fn notifications(
    before: &HashMap<Id, String>,
    now: &[Agent],
    shown: Option<&Id>,
) -> Vec<(Id, &'static str, bool)> {
    let mut out = vec![];
    for a in now {
        if before.get(&a.id()).map(String::as_str) != Some("working") || shown == Some(&a.id()) {
            continue;
        }
        match a.status.as_str() {
            "idle" => out.push((a.id(), "done", false)),
            "blocked" => out.push((a.id(), "needs you", true)),
            _ => {}
        }
    }
    out
}

fn real_home() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(home) = std::env::var_os("PCTL_TEST_REAL_HOME") {
        return Some(home.into());
    }
    home_with_fallback(passwd_home(), std::env::var_os("HOME"))
}

fn home_with_fallback(
    home: Option<PathBuf>,
    fallback: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    home.or_else(|| fallback.map(PathBuf::from).filter(|p| p.is_absolute()))
}

fn passwd_home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut result = std::ptr::null_mut();
    let mut buffer = vec![0u8; 16 * 1024];
    let status = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            entry.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    if status != 0 || result.is_null() || unsafe { (*result).pw_dir.is_null() } {
        return None;
    }
    let home = unsafe { std::ffi::CStr::from_ptr((*result).pw_dir) };
    let home = PathBuf::from(std::ffi::OsStr::from_bytes(home.to_bytes()));
    home.is_absolute().then_some(home)
}

fn same_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    let canon = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon(a) == canon(b)
}

fn shared_target(
    state: &std::path::Path,
    machines: Option<&std::path::Path>,
    home: &std::path::Path,
) -> Option<&'static str> {
    if same_path(state, &home.join(".local/state/pctl")) {
        Some("default state")
    } else if machines.is_some_and(|p| same_path(p, &home.join(".config/pctl/machines"))) {
        Some("saved machines")
    } else {
        None
    }
}

fn harness_caller(has: impl Fn(&str) -> bool) -> bool {
    ["CLAUDECODE", "CODEX_THREAD_ID", "OPENCODE_SESSION_ID"]
        .into_iter()
        .any(has)
}

/// What an act's answer says for a person. An act the app chose to keep quiet about stays quiet,
/// and an older computer's answer has no `say`, so the app's own words stand.
fn said(answer: &Value, own: String) -> String {
    if !own.is_empty() && answer["project_empty"] == true {
        return format!(
            "Project {} is now empty",
            answer["project"].as_str().unwrap_or_default()
        );
    }
    match answer["say"].as_str() {
        Some(say) if !own.is_empty() => say.to_string(),
        _ => own,
    }
}

fn agent_caller_reason(core: &Core, check_ancestry: bool) -> Option<&'static str> {
    let sock = core.state.join("tmux.sock");
    if std::env::var_os("PCTL_AGENT_ID").is_some()
        || std::env::var_os("PCTL_RUN_ID").is_some()
        || std::env::var("TMUX").is_ok_and(|t| {
            t.split(',')
                .next()
                .is_some_and(|s| same_path(std::path::Path::new(s), &sock))
        })
    {
        return Some("launcher context");
    }
    let home = real_home();
    let shared = home
        .as_deref()
        .and_then(|home| shared_target(&core.state, crate::machine::path().as_deref(), home));
    if shared.is_some() && harness_caller(|k| std::env::var_os(k).is_some()) {
        return shared;
    }
    // Before Core initializes state, only inherited markers can be checked without scratch files.
    if !check_ancestry {
        return None;
    }
    let mut sockets = vec![sock];
    if let Some(home) = home.filter(|_| shared.is_some()) {
        let default_sock = home.join(".local/state/pctl/tmux.sock");
        if !sockets.contains(&default_sock) {
            sockets.push(default_sock);
        }
    }
    let mut panes = Vec::new();
    for socket in &sockets {
        // A missing server has no panes; this command never starts one.
        let server = Core {
            state: socket.parent()?.to_path_buf(),
            ..core.clone()
        };
        if let Ok(out) = server.tm(&["list-panes", "-a", "-F", "#{pane_pid}"]) {
            panes.extend(out.lines().filter_map(|p| p.trim().parse::<u32>().ok()));
        }
    }
    (!panes.is_empty()
        && crate::tell::descendant_of(std::process::id(), &panes, crate::tell::parent_pid))
    .then_some(shared.unwrap_or("pane ancestry"))
}

pub fn agent_caller(core: &Core) -> bool {
    agent_caller_reason(core, true).is_some()
}

/// Check session identity before Core creates any files.
pub fn preflight(core: &Core) -> Result<()> {
    crate::action::Actor::from_env(core).require_session(core)
}

/// Open the app until the person leaves it. Never starts a server by itself, here or on another
/// computer: adding the first agent goes through `session add`, which keeps its own start rules.
pub fn run(core: &Core) -> Result<()> {
    preflight(core)?;
    core.retire_old_panel()?;
    core.sweep_temps();
    let _ = core.migrate_project_roots();
    // Documents are drawn here; the reader's questions look up sessions with this binary and state.
    crate::view::export_env(core);
    let (keys, warnings) = Keymap::load();
    let mut app = App::for_terminal(core, core.theme()?, keys);
    app.dark = crate::theme::system_dark().unwrap_or(true);
    app.pal = app.theme.device_palette(app.dark);
    app.appearance = Some(crate::theme::watch_appearance(app.dark));
    app.machines[0].install = core.machine_id().ok();
    app.arranges_here = true;
    match crate::machine::load() {
        Ok(saved) => app.machines.extend(
            saved
                .iter()
                .filter(|m| {
                    if !m.enabled {
                        return false;
                    }
                    if crate::machine::is_self(&m.target) {
                        crate::append_capped(
                            &core.state.join("app-machines.log"),
                            &format!(
                                "{}\t{}\tignored\tSSH target {} is this computer",
                                crate::utc_now(),
                                m.label,
                                m.target
                            ),
                            1 << 20,
                        );
                        return false;
                    }
                    true
                })
                .map(|m| Mach::remote(&m.label, &m.target, core.state.join("app-machines.log"))),
        ),
        Err(e) => app.say(format!("Machines: {e:#}")),
    }
    // Come back where the person left: last project and each project's tab (per viewer, not
    // shared state; a missing or bad file just means the first project).
    let place = core.state.join("app-view.json");
    if let Ok(v) =
        std::fs::read(&place).map(|b| serde_json::from_slice::<Value>(&b).unwrap_or_default())
    {
        app.projects.load(&v["project_preferences"]);
        let machine = v["machine"].as_str().unwrap_or_default();
        for t in v["projects"].as_array().into_iter().flatten() {
            let project = Id::new(
                t["machine"].as_str().unwrap_or_default(),
                t["project"].as_str().unwrap_or_default(),
            );
            if let Some(tabs) = app.tabs_from_json(t, &HashMap::new()) {
                app.tabs.insert(project, tabs);
            }
        }
        // Files of earlier versions: the layout and the agent each project showed. Each agent
        // was a tab then; the tabs are made from these when the project's agents are listed.
        for l in v["layouts"].as_array().into_iter().flatten() {
            let project = Id::new(
                l["machine"].as_str().unwrap_or_default(),
                l["project"].as_str().unwrap_or_default(),
            );
            if let Some(tree) =
                app.tree_from_json(l, &mut HashSet::new(), &HashMap::new(), &HashMap::new())
                && tree.len() > 1
                && !app.tabs.contains_key(&project)
            {
                app.legacy.entry(project).or_default().1 = Some(tree);
            }
        }
        if let Some(tabs) = v["tabs"].as_object() {
            for (k, v) in tabs {
                if let Some(a) = v.as_str() {
                    app.legacy.entry(Id::new("", k)).or_default().0 = Some(a.to_string());
                }
            }
        }
        for t in v["remote_tabs"].as_array().into_iter().flatten() {
            if let [m, p, a] = &t.as_array().cloned().unwrap_or_default()[..]
                && let (Some(m), Some(p), Some(a)) = (m.as_str(), p.as_str(), a.as_str())
            {
                app.legacy.entry(Id::new(m, p)).or_default().0 = Some(a.to_string());
            }
        }
        app.legacy.retain(|p, _| !app.tabs.contains_key(p));
        app.set_project(v["project"].as_str().map(|p| Id::new(machine, p)));
        for r in v["reading"].as_array().into_iter().flatten() {
            if let [m, d, h, b, y] = &r.as_array().cloned().unwrap_or_default()[..]
                && let (Some(m), Some(d), Some(h), Some(b), Some(y)) = (
                    m.as_str(),
                    d.as_str(),
                    h.as_str().and_then(|h| h.parse::<u64>().ok()),
                    b.as_u64(),
                    y.as_u64(),
                )
            {
                let at = mdv::reader::Position {
                    block: b as usize,
                    byte: y as usize,
                };
                app.read_at.insert(Id::new(m, d), (h, at));
            }
        }
        for f in v["folders"].as_array().into_iter().flatten() {
            // `false` hides the list; `true` (older apps) and "files" are the folders; "shown" the project's.
            if let [m, d, on] = &f.as_array().cloned().unwrap_or_default()[..]
                && let (Some(m), Some(d)) = (m.as_str(), d.as_str())
            {
                let list = match on {
                    Value::Bool(false) => Some(None),
                    Value::Bool(true) => Some(Some(mdv::view::List::Files)),
                    Value::String(w) if w == "files" => Some(Some(mdv::view::List::Files)),
                    Value::String(w) if w == "shown" => Some(Some(mdv::view::List::Shown)),
                    _ => None,
                };
                if let Some(list) = list {
                    app.folders_at.insert(Id::new(m, d), list);
                }
            }
        }
        if let Some(name) = v["theme"].as_str() {
            app.customs = crate::theme::custom::load_all().0;
            if let Some(c) = app.customs.iter().find(|c| c.name == name) {
                app.pal = c.palette;
                app.custom = Some(name.to_string());
            }
        }
    }
    if !warnings.is_empty() {
        app.say(format!("Shortcut config: {}", warnings.join("; ")));
    }
    let (tx, rx) = mpsc::channel::<Update>();
    let (req_tx, req_rx) = mpsc::channel::<()>();
    app.refresh = Some(req_tx.clone());
    // Everything that makes the loop look again: terminal input, and lines from the other
    // computers' bridges. The loop sleeps until one of them comes, or something is due.
    let (wake_tx, wake_rx) = mpsc::channel::<Wake>();
    let alarm = alarm::Alarm::start(wake_tx.clone()).ok();
    let ends = Arc::new(AtomicBool::new(false));
    // This computer's panes tell us when they write (over tmux control mode, when it works), and
    // the app's own tmux queries go over the same connections.
    let control = Control::new(core);
    control.serve();
    {
        let (wake, wrote) = (wake_tx.clone(), app.wrote.clone());
        control.on_dirty(Arc::new(move |pane| {
            lock(&wrote).insert(pane.to_string());
            let _ = wake.send(Wake::Push);
        }));
    }
    // A tracked pane wrote: its status is read again; windows or processes changed: a full list.
    {
        let (wrote_tx, wrote_rx) = mpsc::channel::<String>();
        let changed = req_tx.clone();
        control.on_status(
            Arc::new(move |pane| {
                let _ = wrote_tx.send(pane.to_string());
            }),
            Arc::new(move || {
                let _ = changed.send(());
            }),
        );
        let control = control.clone();
        thread::spawn(move || follow_status(&control, &wrote_rx, &req_tx));
    }
    app.control = Some(control);
    app.recorder = Some(Recorder::start(core.clone()));
    let wake = wake_tx.clone();
    let waker: Arc<dyn Fn(bool) + Send + Sync> = Arc::new(move |pushed| {
        let _ = wake.send(if pushed { Wake::Push } else { Wake::Answer });
    });
    for m in app.machines.iter_mut().filter(|m| !m.is_local()) {
        m.set_waker(waker.clone());
    }
    app.machine_waker = Some(waker);
    let observer = core.clone();
    let observer_wake = wake_tx.clone();
    let covered = app.covered.clone();
    let full_every = full_every();
    thread::spawn(move || {
        // Documents, places and layouts are files and are read every time. The sessions (every
        // screen, `ps` per session) are read again only when asked (a poke: the app acted, the
        // status watcher saw a status change, tmux a window or a process end), when the files
        // they come from changed, when some pane's changes do not reach us, or after `full_every`.
        let mut full = true;
        let mut last: Option<(Value, Instant, u64)> = None;
        // This computer arranges its own projects' layouts (bridges do it for other apps too).
        let mut arranger = crate::layouts::Arranger::default();
        loop {
            let sig = bridge::inputs_signature(&observer);
            arranger.look(&observer, sig, last.as_ref().map(|(v, ..)| v));
            let answer = match &last {
                Some((earlier, at, was))
                    if !full
                        && *was == sig
                        && at.elapsed() < full_every
                        && !time_matters(earlier)
                        && covered.load(Ordering::Relaxed) =>
                {
                    bridge::list_reusing(&observer, earlier)
                }
                _ => {
                    let answer = bridge::list(&observer);
                    last = answer
                        .as_ref()
                        .ok()
                        .map(|v| (v.clone(), Instant::now(), sig));
                    answer
                }
            };
            if tx.send(Update::from_list("", answer)).is_err() {
                return;
            }
            let _ = observer_wake.send(Wake::Answer);
            full = match req_rx.recv_timeout(Duration::from_millis(1500)) {
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => false,
                Ok(()) => {
                    while req_rx.try_recv().is_ok() {}
                    true
                }
            };
        }
    });
    // Idle stale sessions move to the installed harness build when `[refresh]` turns it on; the
    // status line says what moved and what waits, each time that changes.
    let sweeper = core.clone();
    let sweep_wake = wake_tx.clone();
    // Leaving waits for the restart in progress: one cut between stop and start leaves it stopped.
    let leaving = Arc::new(AtomicBool::new(false));
    let sweeping = Arc::new(Mutex::new(()));
    let (sweep_leaving, sweep_lock) = (leaving.clone(), sweeping.clone());
    thread::spawn(move || {
        let mut said: Option<String> = None;
        loop {
            let policy = crate::refresh::Policy::load();
            let every = policy.as_ref().map_or(60, |p| p.poll_interval_secs);
            thread::sleep(Duration::from_secs(every.max(1)));
            let Ok(p) = policy else { continue };
            if !(p.enabled && p.app_observer) {
                continue;
            }
            let _sweep = sweep_lock.lock().unwrap_or_else(|e| e.into_inner());
            if sweep_leaving.load(Ordering::Relaxed) {
                return;
            }
            // Another app or a CLI sweep may hold the observation; this one looks next time.
            let Ok(v) = sweeper.session_refresh_idle_while("app_observer", &|| {
                !sweep_leaving.load(Ordering::Relaxed)
            }) else {
                continue;
            };
            let text = v["summary"].as_str().map(str::to_string);
            if let Some(t) = text.as_ref().filter(|t| Some(*t) != said.as_ref())
                && sweep_wake.send(Wake::Notice(t.clone())).is_err()
            {
                return;
            }
            said = text;
        }
    });
    let shown = (|| -> Result<()> {
        let mut _guard = Some(TerminalGuard::enter()?);
        let mut background = viewer_background(&app.pal);
        write_background(&mut io::stdout(), background)?;
        let (mode, bad) = gfx::Mode::from_config();
        if let Some(bad) = bad {
            app.say(bad);
        }
        app.gfx.initialize(mode);
        app.page_live = live::by_click();
        // Ask before starting the input reader, which would compete for the query's reply.
        app.keyboard_supported = supports_keyboard_enhancement().unwrap_or(false);
        app.gfx.measure();
        let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        // Clears what the query may have left on a terminal that prints what it does not know.
        terminal.clear()?;
        // Draw only what changed: an event, a new list, a different screen, or a notice running out.
        let (mut dirty, mut notice) = (true, false);
        let mut viewed: HashMap<String, Vec<String>> = HashMap::new();
        // The last wake was nothing but pushed screens: what is on screen and where did not
        // change, so the housekeeping that follows input and lists is skipped.
        let mut pushed_only = false;
        // When the screen was last drawn, and whether input other than a wheel tick to a program
        // came since (it draws at once).
        let (mut drawn_at, mut keyed) = (Instant::now(), false);
        // Opening the app is the person arriving; a restart in place after an install is not.
        if std::env::var_os("PCTL_RESUMED").is_none() {
            app.become_active(core, true);
        }
        // The terminal input, read on a thread of its own so the loop can sleep on one channel.
        {
            let (wake, ends) = (wake_tx.clone(), ends.clone());
            thread::spawn(move || {
                while !ends.load(Ordering::Relaxed) {
                    match event::poll(Duration::from_millis(250)) {
                        Ok(false) => {}
                        Ok(true) => {
                            // Everything already waiting goes together, so fast typing is one
                            // tmux call and a paste is not split between two passes.
                            let mut batch = vec![];
                            let read = loop {
                                match event::read() {
                                    Ok(ev) => batch.push(ev),
                                    Err(e) => break Err(e),
                                }
                                if batch.len() >= 256 || !event::poll(BUFFERED).unwrap_or(false) {
                                    break Ok(batch);
                                }
                            };
                            let failed = read.is_err();
                            if wake.send(Wake::Input(read)).is_err() || failed {
                                return;
                            }
                        }
                        Err(e) => {
                            let _ = wake.send(Wake::Input(Err(e)));
                            return;
                        }
                    }
                }
            });
        }
        while !app.quit && EXIT_SIGNAL.load(Ordering::Relaxed) == 0 {
            while let Ok(u) = rx.try_recv() {
                app.apply(u);
                dirty = true;
            }
            dirty |= app.tick();
            app.seed_project_orders(core);
            let notice_before = app.notice_at;
            app.save_view(&place, false);
            dirty |= app.notice_at != notice_before;
            dirty |= app.sync_layouts(core);
            dirty |= app.sync_fleet(core);
            app.publish_focus(core);
            if app.restart_due() {
                app.save_view(&place, true);
                app.say("pctl updated · restarting");
                terminal.draw(|f| app.render(f))?;
                // The terminal is given back before the new program takes it over.
                _guard = None;
                let why = app.start_again(core);
                _guard = Some(TerminalGuard::enter()?);
                background = viewer_background(&app.pal);
                write_background(&mut io::stdout(), background)?;
                terminal.clear()?;
                app.gfx.forget();
                app.kitty = false;
                app.restart_failed = true;
                app.say(format!("could not restart pctl: {why}"));
                dirty = true;
            }
            app.claim_new(core);
            // An answer that just came in may free the keys that were waiting for it.
            app.flush_typed_when_free(core);
            // Cells here are read when due, whatever else woke the loop: a computer that pushes
            // often must not keep a quiet local cell from being read.
            let zoom_held = app.waiting_for_zoom();
            dirty |= app.capture_due(core);
            dirty |= app.refresh_graphics(core);
            dirty |= app.follow_theme(core);
            if !std::mem::take(&mut pushed_only) {
                dirty |= app.end_viewers(core);
                dirty |= app.convert_ended(core);
                dirty |= app.remove_ended(core);
                dirty |= app.open_asked(core);
                dirty |= app.place_asked();
                dirty |= app.read_docs(core);
                dirty |= app.drive_docs(core);
                dirty |= app.drive_pictures(core);
                dirty |= app.diagrams.drive(&mut app.gfx);
                dirty |= app.drive_live();
                app.sync_watches();
                for machine in &app.machines {
                    if machine.unusable().is_some() {
                        viewed.remove(&machine.id);
                        continue;
                    }
                    let runs: Vec<String> = app
                        .on_screen()
                        .iter()
                        .filter(|id| id.machine == machine.id)
                        .filter_map(|id| app.agents.iter().find(|a| a.id() == *id)?.run.clone())
                        .collect();
                    if viewed.get(&machine.id) != Some(&runs) {
                        if machine.is_local() {
                            core.set_app_viewed(&runs, "", true)?;
                        } else {
                            let _ = machine.request(
                                json!({"op":"view", "runs":runs, "input_recorded_first":true}),
                                None,
                            );
                        }
                        viewed.insert(machine.id.clone(), runs);
                    }
                }
            }
            let live = app.notice_live();
            dirty |= live != std::mem::replace(&mut notice, live);
            // Keep mode switches and the following frame on the same stdout lock.
            let mut out = io::stdout().lock();
            app.sync_keyboard(&mut out);
            let next = viewer_background(&app.pal);
            if next != background {
                write_background(&mut out, next)?;
                background = next;
            }
            // During a wheel stream a draw waits for its frame; anything else draws now.
            let held = dirty
                && !keyed
                && app.wheel_at.is_some_and(|t| t.elapsed() < WHEEL_STREAM)
                && drawn_at.elapsed() < app.wheel_frame;
            // Keep the previous frame while the resized program redraws; never replace it with a blank.
            if !held && !zoom_held && std::mem::take(&mut dirty) {
                terminal.draw(|f| app.render(f))?;
                (drawn_at, keyed) = (Instant::now(), false);
                dirty |= app.sync_pictures();
            }
            drop(out);
            let wait = app.due_in();
            let wait = if app.waiting() { wait.min(SOON) } else { wait };
            let wait = if held {
                wait.min(app.wheel_frame.saturating_sub(drawn_at.elapsed()))
            } else {
                wait
            };
            // Sleep until input or a line from a bridge comes, or something is due.
            let first = match wait_for(&wake_rx, wait, app.typing_until, alarm.as_ref()) {
                Ok(w) => w,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => None,
            };
            if let Some(first) = first {
                // Everything already waiting goes in one go, so fast typing is one tmux call and
                // a burst of pushed screens is one draw.
                let (mut typed, mut pushed, mut other) = (false, false, false);
                for w in
                    std::iter::once(first).chain(std::iter::from_fn(|| wake_rx.try_recv().ok()))
                {
                    match w {
                        Wake::Input(events) => {
                            for ev in events? {
                                let wheel = app.wheel_at;
                                app.handle(core, ev);
                                // Not a wheel tick that went to a program: it draws at once.
                                keyed |= app.wheel_at == wheel;
                                if app.quit {
                                    break;
                                }
                            }
                            typed = true;
                            if app.quit {
                                break;
                            }
                        }
                        Wake::Push => pushed = true,
                        Wake::Answer => typed = true,
                        // A deadline that came while other wakes were waiting: nothing more.
                        Wake::Tick => other = true,
                        Wake::Notice(text) => {
                            app.say(text);
                            other = true;
                        }
                    }
                }
                pushed_only = pushed && !typed;

                if typed {
                    app.place();
                }
                // A wheel tick that went to a program draws nothing by itself: its screen does.
                dirty |= keyed || other;
            }
            app.flush_typed_when_free(core);
        }
        // The input thread notices within its poll time and ends; the process is leaving anyway.
        ends.store(true, Ordering::Relaxed);
        Ok(())
    })();
    leaving.store(true, Ordering::Relaxed);
    if sweeping.try_lock().is_err() {
        // The window may be gone: a failed write must not end the app before the wait below.
        let _ = writeln!(
            io::stderr(),
            "pctl: finishing a harness refresh before leaving"
        );
    }
    drop(sweeping.lock().unwrap_or_else(|e| e.into_inner()));
    if let Some(recorder) = app.recorder.take() {
        recorder.finish();
    }
    app.clear_focus(core);
    let _ = core.leave_app("");
    // Hand the windows back to tmux's own sizing, also after a draw or read error.
    // shortcut: SIGKILL cannot clear manual sizing; reopening the app and leaving clears it.
    for pane in &app.touched {
        let _ = core.tm(&["set-option", "-wu", "-t", pane, "window-size"]);
    }
    // A reader without a cell would run unseen; those on this computer end with the app.
    // shortcut: a reader on another computer stays until that computer's app is opened and its
    // cell closed, or `pctl session remove`.
    for a in app
        .agents
        .iter()
        .filter(|a| a.viewer && a.machine.is_empty())
    {
        let _ = bridge::act_as(
            core,
            &app.actor,
            &json!({"action": "doc_close", "agent": a.name}),
        );
    }
    // Where the person was in each document, to come back there. The anchor's hash is text:
    // JSON numbers do not hold 64 bits.
    for cell in app.panes.keys().copied().collect::<Vec<_>>() {
        app.stash_doc_pane(cell);
    }
    let _ = writeln!(io::stdout(), "{}", quips::goodbye(app.keys.wit));
    if shown.is_ok() || app.machines[0].loaded {
        app.save_view(&place, true);
    }
    let signal = EXIT_SIGNAL.swap(0, Ordering::Relaxed);
    if signal != 0 {
        // SAFETY: the guard restored this signal's previous disposition before leaving its scope.
        unsafe { libc::raise(signal) };
    }
    shown
}

impl App {
    fn for_terminal(core: &Core, theme: ThemeName, keys: Keymap) -> Self {
        let mut app = Self::new(theme, keys);
        app.actor = Actor::at_terminal(core, format!("app/{}", app.app_id));
        app
    }
    fn new(theme: ThemeName, keys: Keymap) -> Self {
        let app_id = crate::id();
        Self {
            actor: Actor::Person {
                device: format!("app/{app_id}"),
            },
            pal: theme.palette(),
            theme,
            custom: None,
            customs: vec![],
            keys,
            machines: vec![Mach::local(bridge::hostname())],
            agents: vec![],
            docs: vec![],
            done_docs: vec![],
            doc_notified: HashMap::new(),
            ending: vec![],
            old_readers: HashSet::new(),
            read_at: HashMap::new(),
            folders_at: HashMap::new(),
            folder_form: None,
            foreground: HashMap::new(),
            open_seen: HashMap::new(),
            asked: vec![],
            shared: HashMap::new(),
            appeared: HashMap::new(),
            stopped_since: HashMap::new(),
            leaving: HashMap::new(),
            arranges_here: false,
            older_seen: HashSet::new(),
            fleet: fleet::Fleet::default(),
            machine_waker: None,
            lost_seen: HashMap::new(),
            ended_runs: HashMap::new(),
            wheel_at: None,
            wheel_frame: WHEEL_FRAME,
            memory_from: None,
            removing: vec![],
            had_cells: HashMap::new(),
            app_id,
            foci: HashMap::new(),
            focus_sent: None,
            layout_seen: HashMap::new(),
            layout_off: HashMap::new(),
            place_seen: HashMap::new(),
            placing: vec![],
            beside: HashMap::new(),
            reads: vec![],
            project: None,
            collapsed: HashSet::new(),
            open_stopped: HashSet::new(),
            projects: projects::Preferences::default(),
            project_check: None,
            project_result: None,
            collapsed_machines: HashSet::new(),
            sidebar: true,
            sidebar_w: 26,
            in_sidebar: false,
            side_off: 0,
            side_max: 0,
            side_area: Rect::default(),
            side_seen: (false, 0, None),
            side_sel: 0,
            panes: HashMap::from([(0, Pane::default())]),
            next_pane: 1,
            tabs: HashMap::new(),
            legacy: HashMap::new(),
            blank: Tree::new(0),
            stamps: 0,
            dragging: None,
            dock: None,
            modal: None,
            menu_parents: Vec::new(),
            prefix: false,
            kitty: false,
            keyboard_supported: false,
            keys_down: vec![],
            ime_held: false,
            ime_commit: None,
            notice: String::new(),
            notice_at: Instant::now(),
            hits: vec![],
            term: Rect::default(),
            zoom_until: None,
            drag: false,
            quit: false,
            refresh: None,
            fresh: HashMap::new(),
            touched: HashSet::new(),
            id: uuid::Uuid::new_v4().to_string(),
            claimed: Instant::now(),
            last_click: None,
            click_undo: None,
            press: None,
            clicks: None,
            picked: false,
            sel: None,
            pane_gesture: None,
            pane_hover: None,
            notified: HashMap::new(),
            typed: None,
            tasks: vec![],
            typing_until: None,
            reading: None,
            exe: exe_stamp(),
            exe_checked: Instant::now(),
            start: exe_stamp().map(|(path, ..)| (path, std::env::args_os().collect())),
            last_input: Instant::now(),
            restart_failed: false,
            gfx: gfx::Graphics::new(),
            page_live: false,
            pics: HashMap::new(),
            want_pics: vec![],
            page_area: HashMap::new(),
            seen_pics: HashSet::new(),
            diagrams: diagram::Diagrams::default(),
            live: None,
            page_at: HashMap::new(),
            view_saved: String::new(),
            view_mine: String::new(),
            theme_checked: Instant::now(),
            dark: true,
            appearance: None,
            view_checked: Instant::now(),
            updated: false,
            control: None,
            wrote: Arc::default(),
            covered: Arc::default(),
            recorder: None,
        }
    }
    fn say(&mut self, text: impl Into<String>) {
        self.notice = text.into();
        self.notice_at = Instant::now();
    }
    /// Whether the status line still shows the last notice.
    fn notice_live(&self) -> bool {
        !self.notice.is_empty() && self.notice_at.elapsed() < Duration::from_secs(8)
    }
    /// Ask this computer's observer for a fresh list.
    fn poke(&self) {
        if let Some(r) = &self.refresh {
            let _ = r.send(());
        }
    }
    /// Ask that computer for a fresh list.
    fn poke_machine(&mut self, machine: &str) {
        match self.machines.iter_mut().find(|m| m.id == machine) {
            Some(m) if !m.is_local() => m.poke(),
            _ => self.poke(),
        }
    }

    fn mach(&self, machine: &str) -> Option<&Mach> {
        self.machines.iter().find(|m| m.id == machine)
    }
    /// Whether the sidebar shows machines: only when some are saved.
    fn multi(&self) -> bool {
        self.machines.len() > 1
    }
    fn local_connected(&self) -> bool {
        self.machines[0].connected
    }
    /// The machine's name as the person sees it.
    fn label(&self, machine: &str) -> String {
        self.mach(machine)
            .map_or(machine.to_string(), |m| m.label.clone())
    }
    /// Why that computer cannot be used right now: "<label> is down: …", or None.
    fn refused(&self, machine: &str) -> Option<String> {
        let m = self.mach(machine)?;
        m.unusable().map(|why| {
            if why == "connecting" {
                format!("{} is still connecting", m.label)
            } else {
                format!("{} is down: {why}", m.label)
            }
        })
    }
    /// Send one request to a computer; the refusal is said and None returned when it cannot be.
    fn request(
        &mut self,
        machine: &str,
        op: Value,
        within: Option<Duration>,
    ) -> Option<mpsc::Receiver<Result<Value>>> {
        if let Some(why) = self.refused(machine) {
            self.say(why);
            return None;
        }
        let typing = !machine.is_empty()
            && (op["op"] == "paste" || op["op"] == "keys" && op["typing"] != false);
        match self.mach(machine)?.request(op, within) {
            Ok(rx) => {
                if typing {
                    self.typing_until = Some(Instant::now() + TYPING_WARM);
                }
                Some(rx)
            }
            Err(why) => {
                self.say(why);
                None
            }
        }
    }

    /// Keep the other computers going and collect the answers that came in. Whether to redraw.
    /// What `app-view.json` holds: the last project, each project's tabs, the theme and where the
    /// person was in each document. The anchor's hash is text: JSON numbers do not hold 64 bits.
    fn view_json(&mut self) -> Value {
        for cell in self.panes.keys().copied().collect::<Vec<_>>() {
            self.stash_doc_pane(cell);
        }
        let reading: Vec<Value> = self
            .read_at
            .iter()
            .take(200)
            .map(|(d, (hash, p))| json!([d.machine, d.name, hash.to_string(), p.block, p.byte]))
            .collect();
        let folders: Vec<Value> = self
            .folders_at
            .iter()
            .take(200)
            .map(|(d, on)| {
                let on = match on {
                    None => json!(false),
                    Some(mdv::view::List::Files) => json!("files"),
                    Some(mdv::view::List::Shown) => json!("shown"),
                };
                json!([d.machine, d.name, on])
            })
            .collect();
        json!({
            "machine": self.project.as_ref().filter(|p|p.name!=crate::memory::PROJECT).map(|p| &p.machine), "project": self.project.as_ref().filter(|p|p.name!=crate::memory::PROJECT).map(|p| &p.name),
            "projects": self.tabs_json(), "theme": self.custom, "reading": reading, "folders": folders,
            "project_preferences": self.projects.json(),
        })
    }
    /// A place the person just made is saved on the next tick, not up to a second later.
    fn save_soon(&mut self) {
        self.view_checked = Instant::now() - Duration::from_secs(1);
    }
    /// Write app-view.json when what it holds changed: looked at once a second, so a closed
    /// terminal window or a dropped ssh (no chance to leave) loses at most a second of changes.
    /// `force` (leaving) writes at once. Nothing is written before this computer's first list:
    /// the tabs are not made from the agents yet, and a file read at start would be thrown away.
    fn save_view(&mut self, place: &std::path::Path, force: bool) {
        if !force
            && (self.view_checked.elapsed() < Duration::from_secs(1) || !self.machines[0].loaded)
        {
            return;
        }
        self.view_checked = Instant::now();
        // Nothing of this app's changed since it last wrote: no lock, no read, no write. (Another
        // viewer's edits are only merged into a write of ours.)
        let mine = self.view_json().to_string();
        if !force && mine == self.view_mine && !self.projects.pending() {
            return;
        }
        // Merge project preferences under the registry lock. Another live viewer keeps its
        // focus, but its unrelated tab save must not undo a visibility/order edit.
        use fs2::FileExt;
        use std::os::unix::fs::OpenOptionsExt;
        let Ok(guard) = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(place.with_file_name("registry.lock"))
        else {
            return self.view_save_failed("cannot open the settings lock");
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match guard.try_lock_exclusive() {
                Ok(()) => break,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if !force {
                        return self.save_soon();
                    }
                    if Instant::now() >= deadline {
                        return self.view_save_failed("settings lock timed out");
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return self.view_save_failed("cannot lock settings"),
            }
        }
        let mut v = self.view_json();
        let disk = match std::fs::read(place) {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(v) => v,
                Err(_) => {
                    return self
                        .view_save_failed("app-view.json is malformed; repair it before leaving");
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                json!({"project_preferences":self.projects.json()})
            }
            Err(_) => {
                return self.view_save_failed("cannot read app-view.json; check its permissions");
            }
        };
        v["project_preferences"] = self.projects.merged(&disk["project_preferences"]);
        let text = v.to_string();
        let unchanged =
            text == self.view_saved && v["project_preferences"] == disk["project_preferences"];
        if unchanged || crate::atomic_json(place, &v).is_ok() {
            self.view_saved = text;
            self.view_mine = mine;
            self.projects.saved();
            if self.notice.starts_with("View settings not saved:") {
                self.say("View settings saved");
            }
        } else {
            self.view_save_failed("cannot write app-view.json; check its permissions");
        }
    }
    fn view_save_failed(&mut self, why: &str) {
        let message = format!("View settings not saved: {why}. Changes remain only in this app.");
        if self.notice != message {
            self.say(message);
        }
    }
    /// The program was replaced and the person is not in the middle of anything: no key or click
    /// for a few seconds, no menu, form, prefix, drag or text being entered.
    fn restart_due(&self) -> bool {
        self.updated
            && !self.restart_failed
            && self.start.is_some()
            && self.last_input.elapsed() >= UPDATE_QUIET
            && self.modal.is_none()
            && !self.prefix
            && !self.drag
            && self.dragging.is_none()
            && self.dock.is_none()
            && self.press.is_none()
            && self.pane_gesture.is_none()
            && self.typed.is_none()
            && !self.text_entry_open()
    }
    /// Start the new program in this process (same pid and terminal), with the argv and the
    /// environment of this one. The children of this process (tmux clients, ssh bridges) end
    /// and are reaped first, so none is left to turn into a zombie. Only returns when it failed:
    /// the reason.
    fn start_again(&mut self, core: &Core) -> String {
        use std::os::unix::process::CommandExt;
        let Some((path, args)) = self.start.clone() else {
            return "the program's path was not recorded".into();
        };
        if !path.is_file() {
            return format!("{} is gone", path.display());
        }
        if let Some(control) = self.control.take() {
            control.close();
        }
        for m in &mut self.machines {
            m.close();
        }
        self.clear_focus(core);
        let _ = core.set_app_viewed(&[], "", true);
        for pane in &self.touched {
            let _ = core.tm(&["set-option", "-wu", "-t", pane, "window-size"]);
        }
        let mut command = crate::child_command(&path);
        if let Some(argv0) = args.first() {
            command.arg0(argv0);
        }
        command.args(args.iter().skip(1));
        // The new program is not the person arriving: it must not take the pane sizes back.
        command.env("PCTL_RESUMED", "1");
        command.exec().to_string()
    }
    fn tick(&mut self) -> bool {
        let mut dirty = self.drive_reading();
        if !self.updated && self.exe_checked.elapsed() >= update_check() {
            self.exe_checked = Instant::now();
            if let Some((path, len, modified)) = &self.exe
                && exe_meta(path).is_some_and(|(l, m)| (l, m) != (*len, *modified))
            {
                self.updated = true;
                dirty = true;
            }
        }
        let mut updates = vec![];
        for m in &mut self.machines {
            let (changed, update) = m.tick();
            dirty |= changed;
            updates.extend(update);
        }
        for u in updates {
            self.apply(u);
        }
        let pushed: Vec<(u32, Value)> = self.machines.iter_mut().flat_map(Mach::pushed).collect();
        for (id, ev) in pushed {
            dirty |= self.apply_push(id, &ev);
        }
        let mut done = vec![];
        let mut i = 0;
        while i < self.tasks.len() {
            match self.tasks[i].0.try_recv() {
                Err(mpsc::TryRecvError::Empty) => i += 1,
                answer => {
                    let (_, task) = self.tasks.remove(i);
                    done.push((
                        task,
                        answer.unwrap_or_else(|_| Err(anyhow::anyhow!("no answer"))),
                    ));
                }
            }
        }
        for (task, answer) in done {
            dirty |= !(matches!(&task, Task::Keys(_) | Task::Paste(_))
                && answer.as_ref().is_ok_and(|value| value["ok"] == true));
            self.finish(task, answer);
        }
        if let Some((a, rx)) = self.reading.take() {
            match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => self.reading = Some((a, rx)),
                read => {
                    self.image_read(
                        a,
                        read.unwrap_or_else(|_| Err(anyhow::anyhow!("no answer"))),
                    );
                    dirty = true;
                }
            }
        }
        dirty | self.drive_dock()
    }
    /// A screen or a change the bridge of another computer pushed for a cell. Whether the screen
    /// changed.
    fn apply_push(&mut self, id: u32, ev: &Value) -> bool {
        if ev["ev"] == "changed" {
            let machine = self.agent_in(id).map(|a| a.machine.clone());
            let changed = self.blank(id);
            if let Some(m) = machine {
                self.poke_machine(&m);
            }
            return changed;
        }
        let screen = Screen::from_answer(ev);
        let inner = self.panes.get(&id).map_or(Rect::default(), |p| p.inner);
        let generation = self
            .agent_in(id)
            .and_then(|a| self.mach(&a.machine))
            .map_or(0, Mach::generation);
        let buffer = (!screen.alt && screen.size == (inner.width, inner.height))
            .then(|| {
                let value = ev.get("buffer")?;
                Some(RemoteBuffer {
                    rows: term::parse_capture(value["rows"].as_str()?),
                    above: usize::try_from(value["above"].as_u64()?).ok()?,
                    scroll: usize::try_from(value["scroll"].as_u64()?).ok()?,
                    size: (
                        u16::try_from(value["width"].as_u64()?).ok()?,
                        u16::try_from(value["height"].as_u64()?).ok()?,
                    ),
                    generation,
                })
            })
            .flatten();
        let mut changed = self.show(id, screen);
        let view = self.view(id);
        if let Some(rows) = buffer
            .as_ref()
            .and_then(|b| b.window(view.scroll, (inner.width, inner.height)))
        {
            changed |= view.rows.as_slice() != rows;
            view.rows = rows.to_vec();
        }
        view.buffer = buffer;
        changed
    }
    /// Tell each pushing-capable computer which of its cells are on screen, at what size and
    /// scroll. A cell that now shows another agent starts from nothing.
    fn sync_watches(&mut self) {
        if let Some(control) = &self.control {
            let panes: Vec<String> = self
                .visible()
                .into_iter()
                .filter_map(|id| self.agent_in(id).filter(|a| a.machine.is_empty()))
                .filter_map(|a| a.pane.clone())
                .collect();
            control.watch(&panes);
            let tracked: Vec<(String, String, String)> = self
                .agents
                .iter()
                .filter(|a| a.machine.is_empty())
                .filter(|a| matches!(a.status.as_str(), "idle" | "working" | "blocked"))
                .filter_map(|a| Some((a.pane.clone()?, a.harness.clone(), a.status.clone())))
                .collect();
            let kept: Vec<String> = self
                .agents
                .iter()
                .filter(|a| a.machine.is_empty() && matches!(a.status.as_str(), "lost" | "unknown"))
                .filter_map(|a| a.pane.clone())
                .collect();
            self.covered
                .store(control.track(&tracked, &kept), Ordering::Relaxed);
            control.sweep();
        }
        let mut want: HashMap<String, Vec<(u32, machines::Watched)>> = HashMap::new();
        for id in self.visible() {
            let Some(a) = self
                .agent_in(id)
                .filter(|a| a.running() && !a.machine.is_empty())
            else {
                continue;
            };
            let (Some(pane), Some(run)) = (a.pane.clone(), a.run.clone()) else {
                continue;
            };
            let inner = self.panes.get(&id).map_or(Rect::default(), |p| p.inner);
            if inner.width < 2 || inner.height < 2 {
                continue;
            }
            let (machine, name) = (a.machine.clone(), a.name.clone());
            let owner = (machine.clone(), pane);
            if self.view(id).owner != owner || self.view(id).run.as_deref() != Some(&run) {
                *self.view(id) = View {
                    owner,
                    run: Some(run.clone()),
                    ..View::default()
                };
            }
            let generation = self.mach(&machine).map_or(0, Mach::generation);
            let view = self.view(id);
            let scroll = view
                .buffer
                .as_ref()
                .filter(|b| {
                    view.scroll > 0
                        && b.generation == generation
                        && b.scroll.abs_diff(view.scroll) < 32
                        && b.window(view.scroll, (inner.width, inner.height)).is_some()
                })
                .map_or(view.scroll, |b| b.scroll);
            want.entry(machine)
                .or_default()
                .push((id, (name, run, inner.width, inner.height, scroll)));
        }
        for m in self.machines.iter_mut().filter(|m| !m.is_local()) {
            m.watch(want.get(&m.id).map_or(&[], Vec::as_slice), &self.id);
        }
    }
    /// Whether the bridge pushes this cell's screen, so it is not read here.
    fn pushed(&self, id: u32) -> bool {
        self.agent_in(id)
            .filter(|a| a.running() && a.pane.is_some() && a.run.is_some())
            .and_then(|a| self.mach(&a.machine))
            .is_some_and(Mach::pushing)
    }
    /// Something is in flight, so the loop looks again soon.
    fn waiting(&self) -> bool {
        // Answers from other computers wake the loop themselves; the clipboard thread does not.
        self.zoom_until.is_some()
            || self.reading.is_some()
            || self.pics.values().any(|h| {
                h.page
                    .as_ref()
                    .and_then(|p| p.pdf.as_ref())
                    .is_some_and(|s| matches!(s.text, pdf::TextState::Loading(_)))
            })
            || self.pics.values().any(|h| match h.pic {
                // A page takes seconds in its thread; the loop's own pace is enough to see it done.
                gfx::Pic::Loading(_) => h.page.as_ref().is_none_or(|p| p.pdf.is_some()),
                gfx::Pic::Ready { epoch, .. } => epoch != self.gfx.epoch(),
                gfx::Pic::Pixels { .. } => false,
                gfx::Pic::Failed(_) => false,
            })
    }
    /// An answer for a task: nothing to say when it went well; why it did not otherwise.
    fn finish(&mut self, task: Task, answer: Result<Value>) {
        let failed = match &answer {
            Ok(v) if v["ok"] == json!(true) => None,
            Ok(v) => Some(v["error"].as_str().unwrap_or("failed").to_string()),
            Err(e) => Some(format!("{e:#}")),
        };
        let paste = matches!(task, Task::Paste(_));
        match task {
            Task::FocusMain(cell, doc, request) => {
                let current = self.focused() == cell
                    && !self.in_sidebar
                    && self.modal.is_none()
                    && self
                        .panes
                        .get(&cell)
                        .and_then(|p| p.doc.as_ref())
                        .is_some_and(|d| {
                            d.doc == doc && d.focus_request.as_ref() == Some(&request)
                        });
                if !current {
                    return;
                }
                let selected = answer.as_ref().ok().and_then(|v| {
                    let id = v["agent_id"].as_str()?;
                    self.agents
                        .iter()
                        .find(|a| {
                            a.machine == doc.machine
                                && !a.viewer
                                && a.main == Some(true)
                                && a.main_target.as_ref().is_some_and(|(project, agent)| {
                                    agent == id && v["project_id"] == *project
                                })
                        })
                        .map(Agent::id)
                });
                if let Some(id) = selected {
                    self.show_agent_beside_doc(&id);
                } else {
                    self.say(match answer {
                        Err(e) => format!("Project main unavailable: {e:#}"),
                        Ok(v) => v["error"].as_str().map(String::from).unwrap_or_else(||
                            "Project main unavailable or changed; assign a registered session or try again".into()),
                    });
                }
            }
            // An answer for a list the person has left is dropped.
            Task::Folders(m) if self.folder_form.as_ref().is_none_or(|f| f.on != m) => {}
            Task::Browser(m) => {
                let label = self.label(&m);
                let url = answer
                    .ok()
                    .and_then(|v| v["url"].as_str().map(String::from));
                self.say(match (failed, url) {
                    (Some(e), _) if e.starts_with("no PCTL mobile listener") => format!("{label} has {e}"),
                    (Some(e), _) => format!("{label}: {e}"),
                    (None, Some(url)) if crate::web::docs::reachable(&url) => {
                        match crate::web::docs::open_url(&url) {
                            Ok(()) => "Opened document in browser".into(),
                            Err(e) => format!("{e:#}"),
                        }
                    }
                    (None, _) => format!(
                        "{label}'s PCTL mobile listener is not reachable from here: set [web] listen there to its tailnet IP"
                    ),
                });
            }
            Task::Page(doc) => {
                let label = self.label(&doc.machine);
                let opened = match (failed, answer) {
                    (Some(e), _) => Err(anyhow::anyhow!("{label}: {e}")),
                    (None, Ok(v)) => docs::page_copy(&doc, &v)
                        .and_then(|page| crate::web::docs::open_page(&page)),
                    (None, Err(e)) => Err(e),
                };
                self.page_opened(opened);
            }
            Task::Folders(_) => match failed {
                Some(e) => self.folder_back(Some(e), None),
                None => self.folder_menu(Ok(answer.unwrap_or_default())),
            },
            Task::ProjectInfo(p, request, restore) => {
                if self.project_check.as_ref() == Some(&request)
                    && matches!(&self.modal, Some(Modal::Menu { title, .. }) if title == &format!("Checking {} on {}…", p.name, self.label(&p.machine)))
                {
                    let status = match failed {
                        Some(e) => format!("Path unverified: {e}"),
                        None => answer.as_ref().unwrap()["path_status"]
                            .as_str()
                            .unwrap_or("Path unverified")
                            .to_string(),
                    };
                    self.project_details(p, status);
                    if let (
                        Some((old_x, old_y, old_sel)),
                        Some(Modal::Menu {
                            x, y, sel, items, ..
                        }),
                    ) = (restore, &mut self.modal)
                    {
                        *x = old_x;
                        *y = old_y;
                        *sel = old_sel.min(items.len().saturating_sub(1));
                    }
                }
            }
            Task::ProjectRoot(p, request) => {
                if let Some(Modal::Form(f)) = &mut self.modal
                    && f.root.as_ref() == Some(&p)
                    && f.request == request
                    && f.busy
                {
                    match failed {
                        Some(e) => {
                            f.busy = false;
                            f.error = e;
                        }
                        None => {
                            self.modal = None;
                            self.say("Root reconnected; session working directories and conversations unchanged");
                            self.poke_machine(&p.machine);
                        }
                    }
                }
            }
            Task::Image { agent, rest, kb } => match failed {
                Some(e) if e.starts_with("changed:") => self.changed(&agent),
                Some(e) => self.say(format!("Image not sent: {e}")),
                None => self.send_next(agent, rest, kb),
            },
            Task::Keys(a) | Task::Paste(a) => match failed {
                Some(e) if e.starts_with("changed:") => self.changed(&a),
                Some(e) if paste => self.say(format!("Could not paste: {e}")),
                Some(e) => self.say(format!("Could not type into {}: {e}", a.name)),
                None => {}
            },
            Task::Act { machine, ok, then } => {
                let form = matches!(then, Then::ProjectAdded(..));
                match failed {
                    Some(e) => {
                        if let Then::ProjectStop(p, _) = &then {
                            self.project_stop_result(p.clone(), e);
                        } else if form && let Some(Modal::Form(f)) = &mut self.modal {
                            f.busy = false;
                            f.error = e;
                        } else {
                            self.say(e);
                        }
                    }
                    None => {
                        if form {
                            self.modal = None;
                        }
                        let ok = said(answer.as_ref().unwrap(), ok);
                        if !ok.is_empty() {
                            self.say(ok);
                        }
                        self.after(then);
                    }
                }
                self.recapture();
                self.poke_machine(&machine);
            }
        }
    }

    /// How many of the pane's own rows a cell holds above the first drawn one.
    fn rows_skip(&self, id: u32) -> u16 {
        self.panes.get(&id).map_or(0, |p| {
            if p.view.scroll == 0 {
                p.view.size.1.saturating_sub(p.inner.height)
            } else {
                0
            }
        })
    }
    fn cell_at(&self, id: u32, column: u16, row: u16) -> term::Cell {
        let (inner, rows) = self
            .panes
            .get(&id)
            .map_or((Rect::default(), 0), |p| (p.inner, p.view.rows.len()));
        view_cell(inner, self.rows_skip(id), rows, column, row)
    }
    /// A drag uses the shared clipboard routing; a plain click or empty selection copies nothing.
    /// A plain click at view cell (`row`, `col`) of a cell, for the program in it when it reads the
    /// mouse (full screen, SGR): press and release as it asks, like the wheel. Else nothing: the
    /// click only focused the cell.
    fn click_through(&mut self, core: &Core, id: u32, (row, col): term::Cell) {
        let Some(p) = self.panes.get(&id) else {
            return;
        };
        if !(p.view.alt && p.view.mouse && p.view.sgr && p.view.scroll == 0) {
            return;
        }
        let Some(a) = self.agent_in(id).filter(|a| a.running()).cloned() else {
            return;
        };
        self.queue_input(core, a, true, click_input(col, row), false);
    }
    fn copy_selection(&mut self, picked: bool) {
        let Some((id, a, b)) = self.sel else {
            return;
        };
        if !self.reading_valid(id) {
            self.invalidate_reading(id);
            return;
        }
        if a == b && !picked {
            self.sel = None;
            return;
        }
        let text = self
            .panes
            .get(&id)
            .map(|p| term::selection_text(p.reading.as_ref().unwrap().rows.as_ref(), a, b))
            .unwrap_or_default();
        if text.is_empty() {
            return;
        }
        let count = text.chars().count();
        if text.len() >= clipboard::MAX_COPY {
            self.say(format!("Selection too long to copy ({count} characters)"));
            return;
        }
        match clipboard::copy_text(&text) {
            Ok(way) => self.say(way.status(count)),
            Err(error) => self.say(format!("Copy failed: {error}")),
        }
    }

    fn apply(&mut self, u: Update) {
        let Some(mi) = self.machines.iter().position(|m| m.id == u.machine) else {
            return;
        };
        // The statuses this app watched before this update, for the notifications below.
        let before: HashMap<Id, String> = self
            .agents
            .iter()
            .filter(|a| a.machine == u.machine)
            .map(|a| (a.id(), a.status.clone()))
            .collect();
        // An agent that shows up after this computer was first listed may have been made by an app
        // that is about to give it a cell in the shared layout: wait a moment before placing it.
        let loaded = self.machines[mi].loaded;
        let appeared: Vec<Id> = (loaded && u.agents.is_ok())
            .then(|| {
                u.agents
                    .as_ref()
                    .ok()
                    .into_iter()
                    .flatten()
                    .filter_map(|s| {
                        let id = Id::new(&u.machine, s["name"].as_str()?);
                        (!before.contains_key(&id)).then_some(id)
                    })
            })
            .into_iter()
            .flatten()
            .collect();
        for id in appeared {
            self.appeared.insert(id, Instant::now());
        }
        let doc_before: Vec<DocRow> = self
            .docs
            .iter()
            .filter(|d| d.machine == u.machine)
            .cloned()
            .collect();
        // A failed list (a timeout on a busy computer) changes nothing it shows: not the projects,
        // so the project on screen does not vanish and send the person elsewhere.
        let listed = u.docs.is_some();
        if let Some(mut docs) = u.docs {
            // A PDF of another computer is a card where its owner draws it for a terminal that draws pictures.
            let drawn_there = self.gfx.pictures()
                && !u.machine.is_empty()
                && self.machines[mi].can("doc_picture");
            for d in &mut docs {
                d.drawn_there = drawn_there;
            }
            self.docs.retain(|d| d.machine != u.machine);
            self.docs.extend(docs);
            // The retired ones arrive when they changed; otherwise the ones held stay.
            if let Some(done) = u.done_docs {
                self.done_docs.retain(|d| d.machine != u.machine);
                self.done_docs.extend(done);
            }
            self.resolve_want_docs();
            self.close_retired(&doc_before);
        }
        let watched = self.machines[mi].loaded;
        // An ask to open (`pctl show --open`) is acted on once. A computer seen for the first
        // time only sets the baseline: shows from before the app started open nothing.
        let mut asks = vec![];
        for d in self
            .docs
            .iter()
            .filter(|d| d.machine == u.machine && d.open.is_some())
        {
            let before = self
                .open_seen
                .insert(Id::new(&d.machine, &d.id), d.open_seq);
            if watched
                && d.open_seq > before.unwrap_or(0)
                && !self.projects.hidden(&Id::new(&d.machine, &d.project))
            {
                asks.push(d.clone());
            }
        }
        self.asked.extend(asks);
        self.foci.insert(
            u.machine.clone(),
            u.foci
                .iter()
                .filter(|(app, ..)| *app != self.app_id)
                .cloned()
                .collect(),
        );
        for (name, seq) in &u.layouts {
            self.layout_seen.insert(Id::new(&u.machine, name), *seq);
        }
        // Placing requests too: a computer seen for the first time only sets the baseline.
        let seen = self.place_seen.entry(u.machine.clone()).or_insert(0);
        let last = *seen;
        for r in &u.places {
            *seen = (*seen).max(r.seq);
            if watched && r.seq > last {
                self.placing.push((u.machine.clone(), r.clone()));
            }
        }
        self.machines[mi].loaded = true;
        self.machines[mi].connected = u.connected;
        self.machines[mi].load = u.load.clone();
        if listed {
            self.machines[mi].projects = u.projects;
            self.machines[mi].project_ids = u.project_ids;
            self.machines[mi].project_ordered = u.project_ordered;
            self.projects.seed_due.insert(u.machine.clone());
            self.machines[mi].gone_projects = u.gone_projects;
        }
        let agents_ok = u.agents.is_ok();
        match u.agents {
            Ok(rows) => {
                self.agents.retain(|a| a.machine != u.machine);
                self.foreground.retain(|id, _| id.machine != u.machine);
                self.foreground.extend(rows.iter().filter_map(|s| {
                    Some((
                        Id::new(&u.machine, s["name"].as_str()?),
                        s["foreground"]["harness"].as_str()?.to_string(),
                    ))
                }));
                self.agents.extend(rows.iter().map(|s| {
                    Agent {
                        machine: u.machine.clone(),
                        name: s["name"].as_str().unwrap_or_default().into(),
                        agent_id: s["agent_id"].as_str().unwrap_or_default().into(),
                        project: s["project"].as_str().unwrap_or_default().into(),
                        status: s["status"].as_str().unwrap_or("unknown").into(),
                        harness: s["harness"].as_str().unwrap_or_default().into(),
                        stale: s["stale"] == true,
                        pane: s["pane"].as_str().map(String::from),
                        run: s["run_id"].as_str().map(String::from),
                        queued: s["tell_queue"].as_u64().unwrap_or(0) as usize,
                        typing: s["tell_hold"] == "typing",
                        mixed: s["tell_mixed"] == true,
                        stalled: s["tell_stalled"] == true,
                        over_budget: s["over_start_budget"] == true,
                        quiet: s["quiet_secs"].as_u64().unwrap_or(0),
                        viewer: s["viewer"].as_bool().unwrap_or(false),
                        main: s["project_main"].as_bool(),
                        main_target: s["project_id"]
                            .as_str()
                            .zip(s["agent_id"].as_str())
                            .map(|(p, a)| (p.into(), a.into())),
                        cwd: s["cwd"].as_str().unwrap_or_default().into(),
                        update: s["update"].as_str().map(String::from),
                    }
                }));
                // A session seen running whose run is over now (it quit, or was stopped).
                for id in self.runs_ended(&u.machine, &before) {
                    self.ended_runs.entry(id).or_insert_with(Instant::now);
                }
            }
            Err(e) => {
                let label = self.machines[mi].label.clone();
                self.say(if self.multi() {
                    format!("Could not read sessions on {label}: {e}")
                } else {
                    format!("Could not read sessions: {e}")
                })
            }
        }
        self.fresh.retain(|id, (_, at)| {
            at.elapsed() < Duration::from_secs(10) && !self.agents.iter().any(|a| a.id() == *id)
        });
        self.agents.extend(
            self.fresh
                .values()
                .filter(|(a, _)| a.machine == u.machine)
                .map(|(a, _)| a.clone()),
        );
        // Readers of earlier apps (a `pctl view` process per document) are ended once: documents
        // are drawn by the app now.
        for a in self
            .agents
            .iter()
            .filter(|a| a.viewer && a.machine == u.machine)
            .filter(|a| {
                !self
                    .panes
                    .values()
                    .any(|p| p.agent.as_ref() == Some(&a.id()))
            })
        {
            if self.old_readers.insert(a.id()) {
                self.ending.push(a.id());
            }
        }
        let names: Vec<String> = self.machines[mi]
            .projects
            .iter()
            .map(|(n, _)| n.clone())
            .collect();
        // The project on screen is gone: from a machine no longer listed, or from its list.
        if self.project.as_ref().is_some_and(|p| {
            self.mach(&p.machine).is_none()
                || (p.machine == u.machine
                    && p.name != crate::memory::PROJECT
                    && !names.contains(&p.name))
        }) {
            self.set_project(None);
        }
        if self.project.is_none() {
            let running = |m: &Mach| {
                m.projects
                    .iter()
                    .find(|(p, _)| {
                        !self.projects.hidden(&Id::new(&m.id, p))
                            && self
                                .agents
                                .iter()
                                .any(|a| a.machine == m.id && &a.project == p && a.running())
                    })
                    .or_else(|| {
                        m.projects
                            .iter()
                            .find(|(p, _)| !self.projects.hidden(&Id::new(&m.id, p)))
                    })
                    .map(|(p, _)| Id::new(&m.id, p))
            };
            let first = self.machines.iter().find_map(running);
            self.set_project(first);
        }
        if listed {
            let gone: Vec<Id> = self
                .tabs
                .keys()
                .filter(|p| {
                    p.machine == u.machine
                        && p.name != crate::memory::PROJECT
                        && !names.contains(&p.name)
                })
                .cloned()
                .collect();
            for p in gone {
                if let Some(tabs) = self.tabs.remove(&p) {
                    for cell in tabs.list.iter().flat_map(|t| t.tree.leaves()) {
                        self.drop_cell(*cell);
                    }
                }
            }
            self.legacy
                .retain(|p, _| p.machine != u.machine || names.contains(&p.name));
        }
        // The tabs of this computer's projects follow their agents: new ones get a place by
        // role, closed ones free theirs. Not while the list failed.
        if agents_ok {
            // Closed and stopped ones leave first, so a new worker can take the place they freed.
            // A computer that arranges its projects itself does all this there: an app doing it
            // too would send its own result as the person's (a closed tab's workers placed again).
            if !self.arranges(&u.machine) {
                self.prune(&u.machine);
                self.forget_reused_names(&u.machine);
                self.release_stopped(&u.machine);
            }
            for p in &names {
                self.settle_tabs(&Id::new(&u.machine, p));
            }
        }
        self.notified
            .retain(|id, _| self.agents.iter().any(|a| a.id() == *id));
        if watched {
            let shown = self.current().map(Agent::id);
            // An agent in any cell on screen is being looked at, not only the focused one.
            let seen = self.on_screen();
            let now: Vec<Agent> = self
                .agents
                .iter()
                .filter(|a| {
                    !a.viewer
                        && a.machine == u.machine
                        && (!seen.contains(&a.id()) || shown == Some(a.id()))
                })
                .cloned()
                .collect();
            for (id, text, bell) in notifications(&before, &now, shown.as_ref()) {
                let at = Instant::now();
                if may_notify(self.notified.get(&id).copied(), at) {
                    self.notified.insert(id.clone(), at);
                    let name = if id.machine.is_empty() {
                        id.name.clone()
                    } else {
                        format!("{}/{}", self.label(&id.machine), id.name)
                    };
                    write_out(&notice_sequence(&name, text, bell));
                    // Terminals that ignore OSC 777 (MATE Terminal) get a desktop notice instead.
                    crate::notify::desktop(&notice_body(&name, text));
                }
            }
        }
        // A document that arrived is announced; nothing opens and no focus moves.
        let now: Vec<DocRow> = self
            .docs
            .iter()
            .filter(|d| d.machine == u.machine)
            .cloned()
            .collect();
        for d in docs::arrivals(&doc_before, &now, watched) {
            let at = Instant::now();
            let key = Id::new(&d.machine, &d.id);
            if may_notify(self.doc_notified.get(&key).copied(), at) {
                self.doc_notified.insert(key, at);
                let who = d.by.as_deref().unwrap_or("pctl");
                let who = if d.machine.is_empty() {
                    who.to_string()
                } else {
                    format!("{}/{who}", self.label(&d.machine))
                };
                let text = format!("wants you to read {}", sanitize(&d.title));
                write_out(&notice_sequence(&who, &text, false));
                crate::notify::desktop(&notice_body(&who, &text));
            }
        }
        self.doc_notified.retain(|k, _| {
            self.docs
                .iter()
                .any(|d| d.machine == k.machine && d.id == k.name)
        });
    }
    /// The agent in the focused cell.
    fn current(&self) -> Option<&Agent> {
        self.agent_in(self.focused())
    }
    fn agent_in(&self, id: u32) -> Option<&Agent> {
        let want = self.panes.get(&id)?.agent.as_ref()?;
        self.agents
            .iter()
            .find(|a| a.machine == want.machine && a.name == want.name)
    }
    fn project_agents(&self, project: &Id) -> Vec<&Agent> {
        self.agents
            .iter()
            .filter(|a| a.machine == project.machine && a.project == project.name && !a.viewer)
            .collect()
    }

    // ---- cells ----

    fn focused(&self) -> u32 {
        *self.tree().focused()
    }
    /// The cells on screen now, in reading order.
    fn visible(&self) -> Vec<u32> {
        let leaves = self.tree().leaves();
        self.tree()
            .shown()
            .into_iter()
            .filter_map(|i| leaves.get(i).map(|id| **id))
            .collect()
    }
    /// The agents in the cells on screen.
    fn on_screen(&self) -> Vec<Id> {
        self.visible()
            .iter()
            .filter_map(|id| self.panes.get(id)?.agent.clone())
            .collect()
    }
    /// The cell on screen that shows this agent.
    fn pane_of(&self, agent: &Id) -> Option<u32> {
        self.visible().into_iter().find(|id| {
            self.panes
                .get(id)
                .is_some_and(|p| p.agent.as_ref() == Some(agent))
        })
    }
    fn view(&mut self, id: u32) -> &mut View {
        &mut self.panes.entry(id).or_default().view
    }
    fn new_pane(&mut self, agent: Option<Id>) -> u32 {
        let id = self.next_pane;
        self.next_pane += 1;
        self.panes.insert(
            id,
            Pane {
                agent,
                ..Pane::default()
            },
        );
        id
    }
    /// Show another project: its tabs come back as they were, or it starts with one empty cell.
    fn set_project(&mut self, project: Option<Id>) {
        if project.as_ref().is_some_and(|p| self.projects.hidden(p)) {
            return;
        }
        if self.project == project {
            return;
        }
        if let Some(p) = &project {
            self.ensure_tabs(p);
        }
        self.project = project;
        self.sel = None;
        self.dragging = None;
        if let Some(p) = self.project.clone() {
            self.settle_tabs(&p);
        }
        self.place();
        self.ask_sizes();
        self.recapture();
    }
    /// The tabs of a project, once its agents are listed: from the layout an older file kept, and
    /// then by role for every agent that has had no place yet.
    fn settle_tabs(&mut self, p: &Id) {
        self.ensure_tabs(p);
        let mut selected = None;
        if !self.tabs[p].settled {
            if self.project_agents(p).is_empty() && !self.mach(&p.machine).is_some_and(|m| m.loaded)
            {
                return;
            }
            if let Some((agent, tree)) = self.legacy.remove(p) {
                selected = agent;
                self.tabs_from_legacy(p, tree);
            }
            if let Some(t) = self.tabs.get_mut(p) {
                t.settled = true;
            }
        }
        self.note_removed(p);
        if !self.owner_places(p) {
            self.drop_empty_workers(p);
            self.place_new(p);
            self.arrange_main(p);
        }
        // The tab that held the agent the person had selected is the one on screen, with the
        // keyboard in that agent's cell.
        let at = selected.and_then(|name| {
            let tabs = self.tabs.get(p)?;
            tabs.list.iter().enumerate().find_map(|(t, tab)| {
                let i = tab.tree.leaves().iter().position(|c| {
                    self.panes
                        .get(c)
                        .and_then(|x| x.agent.as_ref())
                        .is_some_and(|a| a.name == name)
                })?;
                Some((t, i))
            })
        });
        if let (Some((at, i)), Some(t)) = (at, self.tabs.get_mut(p)) {
            t.active = at;
            t.list[at].tree.focus = i;
        }
    }
    /// An older file (one agent per tab, an optional layout of several cells) keeps only the
    /// layout the person made: it becomes a tab. Every other agent is left without a place, so
    /// it gets the one a fresh start gives it (the main in the first tab, workers in workers tabs).
    // shortcut: a layout of more than four cells (the old limit was 16) is dropped like no layout;
    // nobody is known to have one.
    fn tabs_from_legacy(&mut self, p: &Id, tree: Option<Tree<u32>>) {
        let Some(tree) = tree.filter(|t| t.len() <= layout::MAX_CELLS) else {
            return;
        };
        let placeholder = self.tabs[p].cells();
        let shown: Vec<Id> = tree
            .leaves()
            .iter()
            .filter_map(|c| self.panes.get(c)?.agent.clone())
            .collect();
        let name = shown
            .first()
            .map_or("tab 1".to_string(), |a| a.name.clone());
        for c in placeholder {
            self.panes.remove(&c);
        }
        if let Some(t) = self.tabs.get_mut(p) {
            t.placed = shown.iter().map(|a| a.name.clone()).collect();
            t.list = vec![tabs::Tab::new(&name, tree)];
            t.active = 0;
        }
    }
    /// Read the screens again at once.
    fn recapture(&mut self) {
        for p in self.panes.values_mut() {
            p.view.next = None;
        }
    }
    /// The areas of the cells on screen, from the terminal area.
    fn place(&mut self) {
        if self.term.width == 0 {
            return;
        }
        let titled = self.tree().titled();
        let leaves: Vec<u32> = self.tree().leaves().into_iter().copied().collect();
        for (i, outer) in self.tree().geometry(self.term).cells {
            let Some(id) = leaves.get(i) else {
                continue;
            };
            let mut inner = if titled {
                Rect {
                    y: outer.y + 1,
                    height: outer.height.saturating_sub(1),
                    ..outer
                }
            } else {
                outer
            };
            let pane = self.panes.entry(*id).or_default();
            if pane.agent.is_some() && pane.doc.is_none() && pane.card.is_none() && inner.width > 3
            {
                inner.width -= 1;
            }
            pane.outer = outer;
            pane.inner = inner;
        }
    }
    /// Cells changed: place them and read what their sizes now ask for.
    fn laid_out(&mut self) {
        self.stop_pane_gesture();
        self.sel = None;
        self.place();
        self.recapture();
    }
    fn focus_index(&mut self, i: usize) {
        if i < self.tree().len() {
            if i != self.tree().focus {
                self.stop_pane_gesture();
                for pane in self.panes.values_mut() {
                    if let Some(doc) = pane.doc.as_mut() {
                        doc.focus_request = None;
                    }
                }
            }
            self.tree_mut().focus = i;
            self.sel = None;
            self.in_sidebar = false;
            let cell = *self.tree().focused();
            self.note_read(cell);
        }
    }
    fn focus_pane(&mut self, id: u32) {
        if let Some(i) = self.tree().leaves().iter().position(|p| **p == id) {
            self.focus_index(i);
        }
    }
    /// A new empty cell after the focused one, which takes the focus. None (and a word on the
    /// status line) when the tab holds four.
    fn split(&mut self, dir: Dir) -> Option<u32> {
        self.project.as_ref()?;
        let id = self.new_pane(None);
        if self.tree_mut().split(dir, id) {
            self.stamp(id);
            self.manual_tab(self.tabs().map_or(0, |t| t.active));
            self.laid_out();
            Some(id)
        } else {
            self.panes.remove(&id);
            self.say("A tab holds four cells");
            None
        }
    }
    /// Split, and start a shell in the project's folder in the new cell.
    fn split_terminal(&mut self, core: &Core, dir: Dir) {
        if let (Some(p), Some(cell)) = (self.project.clone(), self.split(dir)) {
            self.start_terminal(core, &p, Some(cell));
        }
    }
    fn close_cell(&mut self) {
        self.close_at(self.tree().focus)
    }
    /// Close the cell with this number (the × of its title row).
    fn close_pane(&mut self, id: u32) {
        if let Some(i) = self.tree().leaves().iter().position(|p| **p == id) {
            self.close_at(i);
        }
    }
    /// Only the view goes; the agent keeps running in its tmux window. The last cell of a tab
    /// takes the tab with it.
    fn close_at(&mut self, i: usize) {
        let leaves: Vec<u32> = self.tree().leaves().into_iter().copied().collect();
        if leaves.get(i).is_some_and(|c| self.is_memory_cell(*c)) {
            return self.close_memory();
        }
        if leaves.len() == 1 {
            let t = self.tabs().map_or(0, |t| t.active);
            return self.close_tab(t);
        }
        if let Some(id) = self.tree_mut().close(i) {
            self.note_closed(&[id]);
            self.drop_cell(id);
            self.laid_out();
        }
    }
    /// A cell stopped showing this: a document's reader is ended (the document stays), an agent
    /// keeps running.
    fn release(&mut self, agent: Option<Id>) {
        if let Some(v) = agent
            && self.agents.iter().any(|a| a.id() == v && a.viewer)
        {
            self.ending.push(v);
        }
    }
    /// The sessions of a computer that were running in `before` (their statuses at the last list)
    /// and whose run is over now.
    fn runs_ended(&self, machine: &str, before: &HashMap<Id, String>) -> Vec<Id> {
        self.agents
            .iter()
            .filter(|a| a.machine == machine && a.ended() && !a.viewer)
            .filter(|a| {
                before.get(&a.id()).is_some_and(|s| {
                    !matches!(s.as_str(), "stopped" | "exited" | "lost" | "starting")
                })
            })
            .map(Agent::id)
            .collect()
    }
    /// A shell that quit and is being closed: not shown as stopped for the moment it takes (a few
    /// seconds at most, in case the close does not come).
    fn is_leaving(&self, a: &Agent) -> bool {
        a.ended()
            && place::closes_on_exit(a)
            && (self.ended_runs.contains_key(&a.id())
                || self
                    .leaving
                    .get(&a.id())
                    .is_some_and(|t| t.elapsed() < LEAVING))
    }
    /// A session whose run ended while this app is the one in use, on a computer that does not
    /// settle ended runs itself (`Core::settle_ended`): a dead pane is stopped for good (so Restart
    /// works), and a shell that quit goes with its cell. Whether anything was asked.
    fn convert_ended(&mut self, core: &Core) -> bool {
        self.leaving
            .retain(|id, t| t.elapsed() < LEAVING && self.agents.iter().any(|a| a.id() == *id));
        if self.ended_runs.is_empty() {
            return false;
        }
        // A restart passes through stopped: a session that runs again by itself is left alone. A
        // computer that arranges settles the run itself; its shell that quit shows as leaving
        // until it is gone.
        let arranged: Vec<Id> = self
            .ended_runs
            .iter()
            .filter(|(id, t)| {
                !self.agents.iter().any(|a| a.id() == **id && a.ended())
                    || (self.arranges(&id.machine)
                        && (t.elapsed() >= LEAVING
                            || !self
                                .agents
                                .iter()
                                .any(|a| a.id() == **id && place::closes_on_exit(a))))
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in arranged {
            self.ended_runs.remove(&id);
        }
        let due: Vec<Id> = self
            .ended_runs
            .iter()
            .filter(|(id, t)| !self.arranges(&id.machine) && t.elapsed() >= ENDED_WAIT)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &due {
            self.ended_runs.remove(id);
        }
        if due.is_empty() || !self.is_active(core) {
            return false;
        }
        let mut asked = false;
        for id in due {
            let Some(a) = self.agents.iter().find(|a| a.id() == id).cloned() else {
                continue;
            };
            // A shell the person typed `exit` in: the cell closes and the session goes, as when the
            // person closes it (the person's model of a terminal).
            if place::closes_on_exit(&a) {
                self.leaving.insert(a.id(), Instant::now());
                let req = json!({"action": "end", "agent": a.name, "run": a.run});
                self.act_on(core, &a.machine, req, String::new(), Then::Nothing);
                asked = true;
            } else if a.status == "exited" {
                // The dead run that was seen, so a run started since is not stopped.
                let req = json!({"action": "stop", "agent": a.name, "run": a.run});
                self.act_on(core, &a.machine, req, String::new(), Then::Nothing);
                asked = true;
            }
        }
        asked
    }
    /// The sessions the person closed the cells of, when they are not running: they leave the
    /// list (no question; the conversation is kept in the closed log).
    fn remove_ended(&mut self, core: &Core) -> bool {
        let ids = std::mem::take(&mut self.removing);
        let mut asked = false;
        for id in ids {
            let Some(a) = self.agents.iter().find(|a| a.id() == id).cloned() else {
                continue;
            };
            if !a.ended() || a.viewer || self.cell_in(&a.project_id(), &id).is_some() {
                continue;
            }
            let req = json!({"action": "close", "agent": a.name});
            let ok = format!("Removed {} from the list (conversation kept)", a.name);
            self.act_on(core, &a.machine, req, ok, Then::Nothing);
            asked = true;
        }
        asked
    }
    /// End the readers whose cells are gone; nothing is left running unseen. Whether anything went.
    fn end_viewers(&mut self, core: &Core) -> bool {
        let ending = std::mem::take(&mut self.ending);
        for v in &ending {
            self.act_on(
                core,
                &v.machine,
                json!({"action": "doc_close", "agent": v.name}),
                String::new(),
                Then::Nothing,
            );
        }
        !ending.is_empty()
    }
    fn move_focus(&mut self, toward: Side) {
        let cells = self.tree().areas(self.term);
        if let Some(i) = Tree::<u32>::neighbor(&cells, self.tree().focus, toward) {
            self.focus_index(i);
        }
    }
    fn resize_cell(&mut self, toward: Side) {
        if self.tree_mut().resize(toward, layout::STEP) {
            self.manual_tab(self.tabs().map_or(0, |t| t.active));
            self.laid_out();
        }
    }
    fn swap_cell(&mut self, forward: bool) {
        let n = self.tree().len();
        if n < 2 {
            return;
        }
        let from = self.tree().focus;
        let to = if forward {
            (from + 1) % n
        } else {
            (from + n - 1) % n
        };
        if self.tree_mut().swap(from, to) {
            self.manual_tab(self.tabs().map_or(0, |t| t.active));
            self.laid_out();
        }
    }
    fn zoom_cell(&mut self) {
        if self.tree_mut().zoom() {
            self.laid_out();
            self.zoom_until = self
                .visible()
                .into_iter()
                .any(|id| {
                    self.agent_in(id).is_some_and(Agent::running)
                        && self.panes.get(&id).is_some_and(|p| {
                            p.view.last.is_some() && p.view.size != (p.inner.width, p.inner.height)
                        })
                })
                .then(|| Instant::now() + ZOOM_REDRAW_WAIT);
        } else {
            self.say("Only one cell to show");
        }
    }

    fn waiting_for_zoom(&mut self) -> bool {
        match self.zoom_until {
            Some(until) if Instant::now() < until => true,
            Some(_) => {
                self.zoom_until = None;
                // A size change and ordinary output cannot acknowledge SIGWINCH redraws.
                self.recapture();
                false
            }
            None => false,
        }
    }

    /// Put an agent in the focused cell (the person's own choice, so the cell in use may change).
    /// An agent already in a cell of the tab on screen is just focused; one shown in another tab
    /// of this project comes from there, so it is never shown twice.
    fn show_agent(&mut self, id: &Id) {
        let shown = self
            .project
            .clone()
            .and_then(|p| Some((p.clone(), self.cell_in(&p, id)?)));
        match shown {
            Some((p, (t, cell))) if self.tabs.get(&p).is_some_and(|x| x.active == t) => {
                self.focus_pane(cell);
            }
            other => {
                if let Some((p, (_, cell))) = other
                    && self.tabs.get_mut(&p).is_some_and(|x| x.remove_cell(cell))
                {
                    self.drop_cell(cell);
                }
                let cell = self.focused();
                let pane = self.panes.entry(cell).or_default();
                let old = pane.agent.replace(id.clone());
                pane.view.next = None;
                self.release(old);
                self.stamp(cell);
            }
        }
    }
    /// Show the agent in the focused cell, whatever its project (the project on screen stays).
    fn show_here(&mut self, id: &Id) {
        self.show_agent(id);
        self.laid_out();
    }
    /// Show the agent in a new cell right of the focused one, whatever its project.
    fn show_beside(&mut self, id: &Id) {
        let here = self.project.clone().and_then(|p| {
            let (t, cell) = self.cell_in(&p, id)?;
            (self.tabs.get(&p)?.active == t).then_some(cell)
        });
        if let Some(cell) = here {
            return self.focus_pane(cell);
        }
        if self.split(Dir::Right).is_some() {
            self.show_agent(id);
        }
    }
    /// The person picked an agent (sidebar, a shortcut): go where it is shown. Else it takes the
    /// focused cell if that is empty, else a new cell in the tab, else a new tab; the cell
    /// that was in use stays as it is.
    fn open_agent(&mut self, id: &Id) {
        let Some(a) = self.agents.iter().find(|a| a.id() == *id).cloned() else {
            return;
        };
        let project = a.project_id();
        self.collapsed.remove(&project);
        if let Some((_, _, cell)) = self.cell_of(id) {
            self.goto_cell(cell);
        } else {
            // Showing the project may give the agent its place by role.
            self.set_project(Some(project.clone()));
            if let Some((_, cell)) = self.cell_in(&project, id) {
                return self.goto_cell(cell);
            }
            let cell = self.cell_for_person(&project);
            if let Some(t) = self.tabs.get_mut(&project) {
                t.placed.insert(a.name.clone());
            }
            let pane = self.panes.entry(cell).or_default();
            pane.agent = Some(a.id());
            pane.view.next = None;
            self.goto_cell(cell);
        }
        self.sel = None;
    }
    fn agent_json(&self, id: u32) -> Value {
        let Some(pane) = self.panes.get(&id) else {
            return json!({});
        };
        let mut v = json!({"cell": pane.cid});
        if pane.auto_placed {
            v["auto_placed"] = json!(true);
        }
        if let Some(a) = &pane.agent {
            v["machine"] = json!(a.machine);
            v["agent"] = json!(a.name);
        }
        // A cell that holds the project's list alone is written as the older apps' gallery cell.
        if let Some(g) = pane.doc.as_ref().and_then(|d| d.list_only.as_ref()) {
            v["gallery"] = json!({"machine": g.machine, "project": g.name});
        } else if let Some(d) = &pane.doc {
            let (form, id) = d.shared_content();
            v[form] = json!({"machine": id.machine, "id": id.name});
        } else if let Some(d) = &pane.want_doc {
            v["doc"] = json!({"machine": d.machine, "id": d.name});
        }
        if let Some(c) = &pane.card {
            v["card"] = json!({"machine": c.machine, "id": c.name});
        }
        v
    }
    /// A layout from the file or the shared document, with a cell for each leaf: the one with that
    /// id in `reuse` when there is one (it keeps its screen and reader), else a new one. An agent in
    /// two cells is kept in one: the cell of `keep` (where this app already shows it), else the
    /// first (`seen` carries the ones met so far); the other cell goes, or is empty if it is alone.
    fn tree_from_json(
        &mut self,
        v: &Value,
        seen: &mut HashSet<Id>,
        reuse: &HashMap<String, u32>,
        keep: &HashMap<Id, String>,
    ) -> Option<Tree<u32>> {
        let pal = self.pal;
        struct Leaf {
            dup: bool,
            pane: u32,
            reused: bool,
            agent: Option<Id>,
            cid: Option<String>,
            /// Its placing order in the shared document, where the owner keeps one.
            at: Option<u64>,
            auto_placed: bool,
            doc: Option<Id>,
            gallery: Option<Id>,
            card: Option<Id>,
        }
        let mut made: Vec<Leaf> = vec![];
        let mut taken: HashSet<u32> = HashSet::new();
        let tree = Tree::from_json(v, &mut |leaf| {
            let cid = leaf["cell"].as_str().map(String::from);
            let named = leaf["agent"]
                .as_str()
                .map(|n| Id::new(leaf["machine"].as_str().unwrap_or_default(), n));
            let allowed = |a: &Id| match keep.get(a) {
                Some(k) => cid.as_ref() == Some(k),
                None => true,
            };
            let agent = named
                .clone()
                .filter(|a| allowed(a) && seen.insert(a.clone()));
            let dup = named.is_some() && agent.is_none();
            let doc = leaf["doc"]["id"]
                .as_str()
                .map(|d| Id::new(leaf["doc"]["machine"].as_str().unwrap_or_default(), d));
            let gallery = leaf["gallery"]["project"]
                .as_str()
                .map(|p| Id::new(leaf["gallery"]["machine"].as_str().unwrap_or_default(), p));
            let card = leaf["card"]["id"]
                .as_str()
                .map(|d| Id::new(leaf["card"]["machine"].as_str().unwrap_or_default(), d));
            let old = cid
                .as_ref()
                .and_then(|c| reuse.get(c))
                .copied()
                .filter(|p| taken.insert(*p));
            let (pane, reused) = match old {
                Some(p) => (p, true),
                None => {
                    let id = self.next_pane;
                    self.next_pane += 1;
                    (id, false)
                }
            };
            made.push(Leaf {
                dup,
                pane,
                reused,
                agent,
                at: leaf["at"].as_u64(),
                auto_placed: leaf["auto_placed"] == true,
                cid,
                doc,
                gallery,
                card,
            });
            Some(pane)
        });
        // A cell for an agent that is shown in another cell goes, and a tab left with nothing but
        // such a cell goes with it (it would stay as an empty cell).
        let mut tree = tree;
        if let Some(t) = tree.as_mut() {
            for i in (0..made.len()).rev() {
                if made[i].dup && t.len() > 1 && t.close(i).is_some() {
                    made.remove(i);
                }
            }
        }
        if made.len() == 1 && made[0].dup {
            return None;
        }
        for l in made {
            // The owner's placing order, so the oldest worker is the same one on every device.
            if let Some(at) = l.at {
                self.stamps = self.stamps.max(at);
            }
            if l.reused {
                let changed = self.panes.get(&l.pane).is_some_and(|p| p.agent != l.agent);
                let has_doc = self
                    .panes
                    .get(&l.pane)
                    .and_then(|p| p.doc.as_ref())
                    .filter(|d| d.list_only.is_none())
                    .map(|d| {
                        let (form, id) = d.shared_content();
                        (form, id.clone())
                    });
                let keep_doc = l.agent.is_none()
                    && l.gallery.is_none()
                    && has_doc.as_ref().is_some_and(|(form, id)| {
                        if *form == "card" {
                            l.card.as_ref() == Some(id)
                        } else {
                            l.doc.as_ref() == Some(id)
                        }
                    });
                if has_doc.is_some() && !keep_doc {
                    self.retire_media_input(l.pane);
                    self.stash_doc_pane(l.pane);
                }
                if let Some(p) = self.panes.get_mut(&l.pane) {
                    // A project's list alone (a gallery cell of an older layout) is a reader cell.
                    let listing = p.doc.as_ref().and_then(|d| d.list_only.clone());
                    if listing != l.gallery {
                        p.doc = l.gallery.clone().map(|g| DocCell::listing(g, &pal));
                    }
                    p.card = l.card.filter(|_| !keep_doc);
                    p.auto_placed = l.auto_placed;
                    if changed {
                        p.agent = l.agent;
                        p.view.next = None;
                    }
                    if let Some(at) = l.at {
                        p.placed = at;
                    }
                    if keep_doc {
                        p.want_doc = None;
                    } else if l.gallery.is_none() {
                        p.doc = None;
                        p.want_doc = l.doc;
                    }
                }
            } else {
                let mut pane = Pane {
                    agent: l.agent,
                    auto_placed: l.auto_placed,
                    want_doc: l.doc,
                    doc: l.gallery.map(|g| DocCell::listing(g, &pal)),
                    card: l.card,
                    ..Pane::default()
                };
                if let Some(c) = l.cid {
                    pane.cid = c;
                }
                if let Some(at) = l.at {
                    pane.placed = at;
                }
                self.panes.insert(l.pane, pane);
            }
        }
        tree
    }

    /// Show nothing for the agent (its pane is gone, holds another run, or its computer is down).
    /// Whether that changed the screen.
    fn blank(&mut self, id: u32) -> bool {
        self.invalidate_reading(id);
        let view = self.view(id);
        view.last = None;
        view.pending = None;
        view.buffer = None;
        !std::mem::take(&mut view.rows).is_empty()
    }

    fn scroll_to(&mut self, id: u32, scroll: usize) {
        let inner = self.panes.get(&id).map_or(Rect::default(), |p| p.inner);
        let generation = self
            .agent_in(id)
            .and_then(|a| self.mach(&a.machine))
            .map_or(0, Mach::generation);
        let view = self.view(id);
        view.scroll = scroll.min(view.max_scroll(inner.height));
        view.next = None;
        if let Some(rows) = view
            .buffer
            .as_ref()
            .filter(|b| b.generation == generation)
            .and_then(|b| b.window(view.scroll, (inner.width, inner.height)))
        {
            view.rows = rows.to_vec();
        }
    }
    /// All the cells that are due.
    fn capture_due(&mut self, core: &Core) -> bool {
        let mut dirty = false;
        for id in self.visible() {
            if self.pushed(id) {
                continue;
            }
            let now = Instant::now();
            let (next, safety) = {
                let v = self.view(id);
                (v.next, v.safety)
            };
            let due = self.owner_changed(id)
                || (self.resized(id) && next.is_none_or(|t| now >= t))
                || match self.controlled_pane(id) {
                    // Read when the pane wrote (not more often than the rate below), and now and
                    // then in case something changed without output.
                    Some(pane) => {
                        (lock(&self.wrote).contains(&pane) && next.is_none_or(|t| now >= t))
                            || safety.is_none_or(|t| now >= t)
                    }
                    None => next.is_none_or(|t| now >= t),
                };
            if due {
                dirty |= self.capture(core, id);
            }
        }
        dirty
    }
    /// When a cell is next read: by timer, or for a cell read by control connection when its pane
    /// has written (at the rate limit) or else at the safety read.
    fn next_read(&self, id: u32) -> Option<Instant> {
        let view = &self.panes.get(&id)?.view;
        if self.owner_changed(id) {
            return None;
        }
        if self.resized(id) {
            return view.next;
        }
        match self.controlled_pane(id) {
            Some(pane) if view.safety.is_some() => {
                if lock(&self.wrote).contains(&pane) {
                    view.next
                } else {
                    view.safety
                }
            }
            _ => view.next,
        }
    }
    /// The cell shows another agent than its screen was read from: read it now, so its window is
    /// asked for the cell's size however quickly the person switched there and back.
    fn owner_changed(&self, id: u32) -> bool {
        let Some(pane) = self.panes.get(&id) else {
            return false;
        };
        let now = self
            .agent_in(id)
            .filter(|a| a.running())
            .filter(|a| a.run.is_some())
            .and_then(|a| Some((a.machine.clone(), a.pane.clone()?)))
            .unwrap_or_default();
        pane.view.owner != now
            || pane.view.run.as_ref() != self.agent_in(id).and_then(|a| a.run.as_ref())
    }
    /// The cell here has another size than its window was asked for: read it to ask again (at
    /// the rate of reads, so a window that cannot be asked is not tried in a loop).
    fn resized(&self, id: u32) -> bool {
        let Some(pane) = self.panes.get(&id) else {
            return false;
        };
        let local = self
            .agent_in(id)
            .is_some_and(|a| a.running() && a.machine.is_empty() && a.pane.is_some());
        local
            && pane.inner.width >= 2
            && pane.inner.height >= 2
            && pane.view.asked != (pane.inner.width, pane.inner.height)
    }
    /// The pane of a cell here whose output reaches us over a control connection, so the cell is
    /// read when the pane wrote and not by timer. (A scrolled-back cell is read by timer.)
    fn controlled_pane(&self, id: u32) -> Option<String> {
        let control = self.control.as_ref()?;
        let a = self
            .agent_in(id)
            .filter(|a| a.running() && a.machine.is_empty())?;
        if self.panes.get(&id)?.view.scroll > 0 {
            return None;
        }
        let pane = a.pane.clone()?;
        control.covers(&pane).then_some(pane)
    }
    /// How long until the first cell is due.
    fn due_in(&self) -> Duration {
        self.visible()
            .iter()
            .filter(|id| !self.pushed(**id))
            .map(|id| {
                self.next_read(*id).map_or(Duration::ZERO, |t| {
                    t.saturating_duration_since(Instant::now())
                })
            })
            .min()
            .unwrap_or(IDLE)
            .min(IDLE)
            .min(self.reading_due())
            .min(self.dock_due())
            .min(if self.gfx.native_active() {
                Duration::from_millis(100)
            } else {
                IDLE
            })
    }
    /// Read a cell's screen and schedule its next read. Whether the screen changed.
    fn capture(&mut self, core: &Core, id: u32) -> bool {
        let controlled = self.controlled_pane(id);
        if let Some(pane) = &controlled {
            lock(&self.wrote).remove(pane);
        }
        let Some(changed) = self.read_screen(core, id) else {
            // The answer from another computer is on its way.
            self.view(id).next = Some(Instant::now() + SOON);
            return false;
        };
        if controlled.is_some() {
            self.scheduled_by_output(id, changed);
            return changed;
        }
        let view = self.view(id);
        view.quiet = if changed { 0 } else { view.quiet + 1 };
        view.safety = None;
        view.next = Some(Instant::now() + capture_every(view.quiet));
        changed
    }
    /// A cell read over the control connection is read again when its pane writes, but not within
    /// 40 ms while it keeps changing (15 ms otherwise), and anyway after `SAFETY`. Right after input
    /// it is read as soon as it writes: the echo is what the person waits for.
    fn scheduled_by_output(&mut self, id: u32, changed: bool) {
        let now = Instant::now();
        let view = self.view(id);
        view.quiet = if changed { 0 } else { view.quiet + 1 };
        let gap = if view
            .input_at
            .is_some_and(|t| now.saturating_duration_since(t) < FOLLOW_INPUT)
        {
            0
        } else if view.quiet <= 2 {
            40
        } else {
            15
        };
        view.next = Some(now + Duration::from_millis(gap));
        view.safety = Some(now + SAFETY);
    }
    /// Read a cell's agent's screen, resizing its window to the cell first. Whether the screen
    /// changed; None while the answer of another computer is still to come.
    fn read_screen(&mut self, core: &Core, id: u32) -> Option<bool> {
        let Some(a) = self.agent_in(id).filter(|a| a.running()).cloned() else {
            self.view(id).owner = Default::default();
            return Some(self.blank(id));
        };
        let (Some(pane), Some(run)) = (a.pane.clone(), a.run.clone()) else {
            self.view(id).owner = Default::default();
            return Some(self.blank(id));
        };
        let owner = (a.machine.clone(), pane.clone());
        if self.view(id).owner != owner || self.view(id).run.as_deref() != Some(&run) {
            *self.view(id) = View {
                owner,
                run: Some(run.clone()),
                ..View::default()
            };
        }
        let inner = self.panes.get(&id).map_or(Rect::default(), |p| p.inner);
        let (w, h) = (inner.width, inner.height);
        if w < 2 || h < 2 {
            return Some(false);
        }
        if !a.machine.is_empty() {
            return self.read_remote(id, &a, &run, (w, h));
        }
        // The window is asked for the cell's size when the cell changed, and again when the pane
        // keeps another size (another app resized it), but only by the app the person is using.
        let now = Instant::now();
        let view = self.view(id);
        let drifted =
            view.size != (0, 0) && view.size != (w, h) && view.refit_at.is_none_or(|t| now >= t);
        if view.asked != (w, h) || drifted {
            view.asked = (w, h);
            view.refit_at = Some(now + REFIT_EVERY);
            if self.is_active(core) {
                // The pane comes from the last list; check it still holds this run before
                // resizing it. The read below checks it again, in its own call.
                // The run is over (or replaced): keep its last screen until the list says so, then
                // the card or the new run takes the cell, with no blank cell in between.
                if bridge::verified(core, &pane, &run).is_err() {
                    self.poke();
                    return Some(false);
                }
                self.touched.insert(pane.clone());
                let _ = bridge::resize(core, &pane, w, h);
            }
        }
        let (scroll, pane_h) = (self.view(id).scroll, self.view(id).size.1);
        let read = match (&self.control, scroll) {
            (Some(control), 0) => control
                .read_screens(&[(&pane, &run, h)])
                .and_then(|mut r| r.pop()),
            // Scrolled back: the same connection, with the pane height the last read gave (a
            // process per read cost two tmux starts per wheel tick).
            (Some(control), _) if pane_h > 0 => control.read_scrolled(
                &pane,
                &run,
                bridge::scroll_range(i64::from(pane_h), h, scroll),
            ),
            _ => None,
        };
        Some(
            match read.unwrap_or_else(|| bridge::read_screen(core, &pane, &run, h, scroll)) {
                Ok(Some(s)) => self.show(id, s),
                // As above: the last screen stays until the list catches up.
                Ok(None) => {
                    self.poke();
                    false
                }
                Err(_) => false,
            },
        )
    }
    /// The screen of an agent on another computer: one request at a time, the answer taken up on a
    /// later pass. The bridge there does the resizing.
    fn read_remote(&mut self, id: u32, a: &Agent, run: &str, (w, h): (u16, u16)) -> Option<bool> {
        if self.refused(&a.machine).is_some() {
            return Some(self.blank(id));
        }
        if let Some(rx) = self.view(id).pending.take() {
            return match rx.try_recv() {
                Ok(Ok(v)) if v["ok"] == json!(true) => Some(self.show(id, Screen::from_answer(&v))),
                Ok(Ok(v))
                    if v["error"]
                        .as_str()
                        .is_some_and(|e| e.starts_with("changed:")) =>
                {
                    self.poke_machine(&a.machine);
                    Some(self.blank(id))
                }
                Ok(_) | Err(mpsc::TryRecvError::Disconnected) => Some(false),
                Err(mpsc::TryRecvError::Empty) => {
                    self.view(id).pending = Some(rx);
                    None
                }
            };
        }
        let op = json!({
            "op": "screen", "agent": a.name, "run": run,
            "width": w, "height": h, "scroll": self.view(id).scroll, "app": self.id,
        });
        let pending = self.request(&a.machine, op, None);
        self.view(id).pending = pending;
        None
    }
    /// Take a screen as a cell's view. Whether it differs from the one shown.
    fn show(&mut self, id: u32, s: Screen) -> bool {
        let inner_h = self.panes.get(&id).map_or(0, |p| p.inner.height);
        let view = self.view(id);
        if view.last.as_ref() == Some(&s) {
            return false;
        }
        view.cursor = s.cursor;
        view.size = s.size;
        view.history = s.history;
        (view.alt, view.mouse, view.sgr) = (s.alt, s.mouse, s.sgr);
        view.scroll = view.scroll.min(view.max_scroll(inner_h));
        view.rows = term::parse_capture(&s.text);
        view.last = Some(s);
        true
    }

    /// Something was typed: the echo is on its way, so look at once and often.
    fn read_soon(&mut self, a: &Agent) {
        let id = self.pane_of(&a.id()).unwrap_or_else(|| self.focused());
        let view = self.view(id);
        view.next = Some(Instant::now());
        view.input_at = view.next;
        view.quiet = 0;
    }
    fn changed(&mut self, a: &Agent) {
        self.say(format!(
            "{} changed (restarted or moved); not typing until the list catches up",
            a.name
        ));
        self.poke_machine(&a.machine);
    }
    fn send_key(&mut self, core: &Core, k: &KeyEvent) {
        if self.is_doc_cell(self.focused()) {
            return self.doc_key(core, *k);
        }
        if self.live_typing(self.focused()) {
            return self.live_key(self.focused(), k);
        }
        if self.is_card_cell(self.focused()) {
            return self.card_key(core, k);
        }
        // A run that ended shows its card: r restarts, s exits to a shell.
        if let Some(a) = self.current().filter(|a| a.ended() || !a.running()) {
            let id = a.id();
            if k.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
                match keys::by_position(*k).code {
                    KeyCode::Char('r') => self.run_act(core, Act::Start(id, false)),
                    KeyCode::Char('s') => self.exit_to_shell(core, &id),
                    _ => {}
                }
            }
            return;
        }
        let Some(a) = self.current().filter(|a| a.running()).cloned() else {
            return;
        };
        let Some((lit, key)) = term::key_args(k) else {
            return;
        };
        let typing = !k.modifiers.is_empty()
            || !matches!(
                k.code,
                KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::PageUp
                    | KeyCode::PageDown
                    | KeyCode::Home
                    | KeyCode::End
            );
        self.queue_input(core, a, lit, key, typing);
    }
    /// Queue input for the agent shown; the main loop sends the queue after each batch of events.
    fn queue(&mut self, core: &Core, a: Agent, lit: bool, key: String) {
        self.queue_input(core, a, lit, key, true);
    }
    fn queue_input(&mut self, core: &Core, a: Agent, lit: bool, key: String, typing: bool) {
        if let Some(why) = self.refused(&a.machine) {
            return self.say(format!("{why}; not typing"));
        }
        if typing && !a.machine.is_empty() {
            self.typing_until = Some(Instant::now() + TYPING_WARM);
        }
        if self.typed.as_ref().is_some_and(|t| {
            let t = &t.agent;
            (&t.machine, &t.name, &t.pane, &t.run) != (&a.machine, &a.name, &a.pane, &a.run)
        }) {
            self.flush_typed(core);
        }
        let shown = self.pane_of(&a.id());
        let batch = self.typed.get_or_insert_with(|| PendingInput {
            agent: a,
            keys: vec![],
            typing: false,
        });
        batch.typing |= typing;
        let parts = &mut batch.keys;
        match parts.last_mut() {
            Some((true, text)) if lit => text.push_str(&key),
            _ => parts.push((lit, key)),
        }
        if let Some(id) = shown {
            self.scroll_to(id, 0);
            self.view(id).buffer = None;
        }
        let Some(batch) = &self.typed else {
            return;
        };
        if batch.keys.iter().map(|(_, k)| k.len()).sum::<usize>() > TYPED_MAX {
            self.flush_typed(core);
        }
    }
    /// Flush each input batch with a bounded window of remote requests. Pointer input can
    /// overlap the previous acknowledgement; typing and paste retain their ordering barriers.
    fn flush_typed_when_free(&mut self, core: &Core) {
        // Input before SIGWINCH redraw can interrupt a TUI's cursor-position query.
        if self.zoom_until.is_some_and(|until| Instant::now() < until) {
            return;
        }
        let busy = self.typed.as_ref().is_some_and(|batch| {
            let a = &batch.agent;
            if a.machine.is_empty() {
                return false;
            }
            let mut keys = 0;
            for (_, task) in &self.tasks {
                match task {
                    Task::Paste(b) if b.id() == a.id() => return true,
                    Task::Keys(b) if b.id() == a.id() => keys += 1,
                    _ => {}
                }
            }
            // The bridge applies requests in order. A second pointer request can cross the
            // network while the first answer returns, without building an unbounded queue.
            keys >= if batch.typing { 1 } else { 2 }
        });
        if !busy {
            self.flush_typed(core);
        }
    }
    /// Send the typed keys: one call checks the run and types them all.
    fn flush_typed(&mut self, core: &Core) {
        let Some(PendingInput {
            agent: a,
            keys: parts,
            typing,
        }) = self.typed.take()
        else {
            return;
        };
        let (Some(pane), Some(run)) = (&a.pane, &a.run) else {
            return self.changed(&a);
        };
        if !a.machine.is_empty() {
            return self.remote_keys(a.clone(), run, &parts, typing);
        }
        let outcome = do_action(
            core,
            &self.actor,
            DoAction::Keys {
                target: a.name.clone(),
                run: Some(run.clone()),
                keys: parts,
                via: Some(Via {
                    pane: pane.clone(),
                    control: self.control.clone(),
                    typing,
                }),
                shell: false,
                seen: None,
            },
        );
        match outcome.kind {
            Kind::Applied => {}
            Kind::Noop => self.changed(&a),
            _ => self.say(format!("Could not type into {}: {}", a.name, outcome.say)),
        }
        self.read_soon(&a);
    }
    /// Type the keys into an agent of another computer; the answer comes back as a task.
    fn remote_keys(&mut self, a: Agent, run: &str, parts: &[(bool, String)], typing: bool) {
        let keys: Vec<Value> = parts
            .iter()
            .map(|(literal, key)| json!({"literal": literal, "key": key}))
            .collect();
        let op = json!({"op": "keys", "agent": a.name, "run": run, "keys": keys, "typing":typing});
        if let Some(rx) = self.request(&a.machine, op, None) {
            self.tasks.push((rx, Task::Keys(a.clone())));
        }
        self.read_soon(&a);
    }
    /// The image-paste key. An agent here sees this clipboard itself, so it only gets the key. An
    /// agent on another computer gets the clipboard's image first, when there is one.
    fn image_paste(&mut self, core: &Core) {
        let Some(a) = self.current().filter(|a| a.running()).cloned() else {
            return;
        };
        if a.machine.is_empty() {
            return self.queue(core, a, false, "C-v".into());
        }
        if self.reading.is_some()
            || self
                .tasks
                .iter()
                .any(|(_, t)| matches!(t, Task::Image { .. }))
        {
            return self.say("Still sending the last image");
        }
        if let Some(why) = self.refused(&a.machine) {
            return self.say(format!("{why}; not pasting"));
        }
        let (tx, rx) = mpsc::channel();
        // Its own thread: the clipboard command may be slow, and the drawing must not wait for it.
        thread::spawn(move || {
            let _ = tx.send(clipboard::read_image());
        });
        self.reading = Some((a, rx));
    }
    /// The local clipboard was read for an agent of another computer.
    fn image_read(&mut self, a: Agent, read: Result<Option<Vec<u8>>>) {
        let Some(run) = a.run.clone() else {
            return self.changed(&a);
        };
        match read {
            Err(e) => self.say(format!("Image not sent: {e:#}")),
            Ok(None) => self.remote_keys(a, &run, &[(false, "C-v".into())], true),
            Ok(Some(png)) => {
                let kb = png.len().div_ceil(1024);
                self.send_next(a.clone(), clip_ops(&a.name, &run, &png), kb);
            }
        }
    }
    /// Send the next request of an image on its way. The key goes last, only after the clipboard
    /// there was set, and ends the chain.
    fn send_next(&mut self, a: Agent, mut rest: VecDeque<Value>, kb: usize) {
        let Some(op) = rest.pop_front() else {
            return;
        };
        let key = op["op"] == "keys";
        if key {
            self.say(format!(
                "Sent image ({kb} KB) to {}",
                self.label(&a.machine)
            ));
        }
        if let Some(rx) = self.request(&a.machine, op, Some(ACT_WITHIN)) {
            let task = if key {
                Task::Keys(a.clone())
            } else {
                Task::Image {
                    agent: a.clone(),
                    rest,
                    kb,
                }
            };
            self.tasks.push((rx, task));
        }
        self.read_soon(&a);
    }
    fn paste(&mut self, core: &Core, text: &str) {
        self.flush_typed(core);
        if self.is_doc_cell(self.focused()) {
            return self.doc_paste(core, text);
        }
        if self.is_card_cell(self.focused()) {
            return;
        }
        let id = self.focused();
        if let Some(p) = self.panes.get_mut(&id)
            && p.reading.take().is_some()
        {
            p.view.scroll = 0;
            p.view.next = None;
            self.sel = None;
            self.stop_pane_gesture();
        }
        let Some(a) = self.current().filter(|a| a.running()).cloned() else {
            return;
        };
        let (Some(pane), Some(run)) = (&a.pane, &a.run) else {
            return self.changed(&a);
        };
        if !a.machine.is_empty() {
            if text.len() > REMOTE_PASTE_MAX {
                return self.say(format!(
                    "Could not paste: {} characters is too much to send to another computer",
                    text.chars().count()
                ));
            }
            let op = json!({"op": "paste", "agent": a.name, "run": run, "text": text});
            if let Some(rx) = self.request(&a.machine, op, None) {
                self.tasks.push((rx, Task::Paste(a.clone())));
            }
            return self.read_soon(&a);
        }
        let outcome = do_action(
            core,
            &self.actor,
            DoAction::Paste {
                target: a.name.clone(),
                run: Some(run.clone()),
                text: text.to_string(),
                via: Some(Via {
                    pane: pane.clone(),
                    control: None,
                    typing: true,
                }),
            },
        );
        match outcome.kind {
            Kind::Applied => {}
            Kind::Noop => self.changed(&a),
            _ => self.say(format!("Could not paste: {}", outcome.say)),
        }
        self.read_soon(&a);
    }

    /// Whether this app is the one the person uses on this computer (or none says so yet): only it
    /// sizes the windows of the panes here.
    fn is_active(&self, core: &Core) -> bool {
        core.app_active().is_none_or(|a| a == self.id)
    }
    /// Hand a note to the recorder. Some(note): there is none (or it stopped); write it here.
    fn note(&self, note: Note) -> Option<Note> {
        match &self.recorder {
            Some(r) => r.ask.send(note).err().map(|mpsc::SendError(n)| n),
            None => Some(note),
        }
    }
    /// The person is using this app (they typed, clicked, scrolled, pasted, gave its window the
    /// focus, resized it, or it just started): record it as the active one on this computer and on
    /// every saved one, so the other apps stop sizing the panes and this one takes the sizes back.
    /// While this app owns sizing, typing and clicking say it at most twice a second; the rest at once.
    fn become_active(&mut self, core: &Core, at_once: bool) {
        let now = Instant::now();
        let at_once = at_once || !self.is_active(core);
        let graphics = self.gfx.pictures();
        if !at_once && now.duration_since(self.claimed) < CLAIM_EVERY {
            // Local ownership says nothing about a web take on another computer.
            for m in self.machines.iter().filter(|m| !m.is_local()) {
                let _ = m.request(
                    json!({"op": "active", "app": self.id, "graphics": graphics, "if_inactive": true}),
                    None,
                );
            }
            return;
        }
        self.claimed = now;
        // While typing it is written off the loop; the first claim and a focus or resize at once.
        let note = Note::Active(self.id.clone(), graphics);
        if at_once || self.note(note).is_some() {
            let _ = core.set_app_active(&self.id, Some(graphics), "", false);
        }
        for m in &mut self.machines {
            m.claim(&self.id, graphics, true);
        }
        for p in self.panes.values_mut() {
            p.view.refit_at = None;
        }
    }
    /// A saved computer that came up (or came back) while this app is the one in use is told so.
    fn claim_new(&mut self, core: &Core) {
        if self.machines.iter().any(Mach::unclaimed) && self.is_active(core) {
            for m in &mut self.machines {
                m.claim(&self.id, self.gfx.pictures(), false);
            }
        }
    }

    fn handle(&mut self, core: &Core, ev: Event) {
        if matches!(ev, Event::FocusLost | Event::Resize(..)) {
            self.stop_pane_gesture();
            self.cancel_dock();
        }
        if self.gfx_reply(&ev) {
            return;
        }
        let ev = match ev {
            Event::Key(k) => match self.ime_key(k) {
                Some(k) => Event::Key(k),
                None => return,
            },
            ev => ev,
        };
        let new_input = matches!(&ev, Event::Key(k) if k.kind != KeyEventKind::Release)
            || matches!(&ev, Event::Mouse(m) if matches!(m.kind, MouseEventKind::Down(_) | MouseEventKind::Drag(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown))
            || matches!(ev, Event::Paste(_) | Event::FocusLost);
        if new_input {
            self.cancel_track_intents();
            for pane in self.panes.values_mut() {
                if let Some(doc) = pane.doc.as_mut() {
                    doc.focus_request = None;
                }
            }
        }
        if !matches!(ev, Event::Resize(..)) {
            self.last_input = Instant::now();
        }
        match &ev {
            Event::Key(k) if k.kind != KeyEventKind::Release => self.become_active(core, false),
            Event::Mouse(m) if m.kind != MouseEventKind::Moved => self.become_active(core, false),
            Event::Paste(_) => self.become_active(core, false),
            Event::FocusGained | Event::Resize(..) => self.become_active(core, true),
            _ => {}
        }
        match ev {
            Event::Key(k) if k.kind != KeyEventKind::Release => self.key(core, k),
            Event::Mouse(m) => self.mouse(core, m),
            Event::Paste(text) if self.modal.is_none() => self.paste(core, &text),
            Event::Paste(text) => {
                let text = text.trim_end_matches('\n');
                match &mut self.modal {
                    Some(Modal::Form(f)) if f.fields[f.focus].choices.is_empty() => {
                        let field = &mut f.fields[f.focus];
                        line::insert(&mut field.value, &mut field.at, text);
                    }
                    Some(Modal::Rename {
                        text: t, at, fresh, ..
                    }) => {
                        if std::mem::take(fresh) {
                            t.clear();
                        }
                        line::insert(t, at, text);
                    }
                    _ => {}
                }
            }
            Event::Resize(..) => {
                self.gfx.measure();
                self.gfx.forget();
                for p in self.panes.values_mut() {
                    p.view.asked = (0, 0);
                }
            }
            _ => {}
        }
    }

    /// Whether a letter key is a command here, not text: then a Korean letter counts as the US
    /// letter on its key, and the keyboard protocol is on.
    fn keys_are_commands(&mut self) -> bool {
        match &self.modal {
            Some(Modal::Rename { .. } | Modal::Form(_)) => false,
            Some(_) => true,
            None if self.prefix
                || self.in_sidebar
                || self.dock.as_ref().is_some_and(dock::Dock::keyboard) =>
            {
                true
            }
            None => {
                let cell = self.focused();
                if self.live_typing(cell) {
                    false
                } else if self.is_doc_cell(cell) {
                    self.navigator_in(cell).is_some_and(|r| r.navigation_keys())
                        || self.reader_in(cell).is_none_or(|r| !r.typing())
                } else {
                    self.is_card_cell(cell) && !self.live_typing(cell)
                }
            }
        }
    }
    /// An input method that starts composing a Korean letter eats the key's press. Under the
    /// keyboard protocol the terminal still reports the release, which counts as the press where
    /// keys are commands. The method then holds that letter and commits it with the next key, as
    /// text: the first Hangul after that is dropped (its key's own release still comes).
    fn ime_key(&mut self, k: KeyEvent) -> Option<KeyEvent> {
        if matches!(
            k.code,
            KeyCode::Modifier(_) | KeyCode::CapsLock | KeyCode::NumLock | KeyCode::ScrollLock
        ) {
            return None;
        }
        let hangul = matches!(k.code, KeyCode::Char(c) if keys::hangul(c));
        if k.kind == KeyEventKind::Release {
            if let Some(i) = self.keys_down.iter().position(|c| *c == k.code) {
                self.keys_down.remove(i);
                return None;
            }
            if !(hangul && self.kitty && self.keys_are_commands()) {
                return None;
            }
            self.ime_held = true;
            return Some(KeyEvent {
                kind: KeyEventKind::Press,
                ..k
            });
        }
        if std::mem::take(&mut self.ime_held) && hangul {
            return None;
        }
        // Without the protocol a composed letter comes only with the key that ends it, in the
        // same read (a Linux input method: ㅂ then Escape); that key is not the person's next one.
        if self
            .ime_commit
            .take()
            .is_some_and(|at| at.elapsed() < IME_COMMIT)
            && matches!(
                k.code,
                KeyCode::Esc | KeyCode::Enter | KeyCode::Tab | KeyCode::Char(' ')
            )
        {
            return None;
        }
        if self.kitty && k.kind == KeyEventKind::Press {
            if self.keys_down.len() >= 8 {
                self.keys_down.remove(0);
            }
            self.keys_down.push(k.code);
        }
        Some(k)
    }
    /// The protocol is asked for while keys are commands and given back for text: Korean text
    /// under it comes only as protocol text, which this app does not read.
    fn sync_keyboard(&mut self, out: &mut impl Write) {
        let want = self.keyboard_supported && self.keys_are_commands();
        if want == self.kitty {
            return;
        }
        let switched = if want {
            execute!(
                out,
                PushKeyboardEnhancementFlags(
                    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                        | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                        | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
                )
            )
        } else {
            execute!(out, PopKeyboardEnhancementFlags)
        };
        if switched.is_ok() {
            self.kitty = want;
            KEYBOARD_PUSHED.store(want, Ordering::Relaxed);
            if want {
                self.keys_down.clear();
            }
        }
    }

    fn key(&mut self, core: &Core, k: KeyEvent) {
        if self.dock.is_some() {
            self.flush_typed(core);
            if self.dock_key(keys::by_position(k)) {
                return;
            }
        }
        let focused = self.focused();
        let reading = self
            .panes
            .get_mut(&focused)
            .and_then(|p| p.reading.take())
            .is_some();
        self.stop_pane_gesture();
        self.sel = None;
        if reading && k.code == KeyCode::Esc && self.modal.is_none() {
            let view = self.view(focused);
            view.scroll = 0;
            view.next = None;
            return;
        }
        let k = if self.keys_are_commands() {
            if !self.kitty && matches!(k.code, KeyCode::Char(c) if keys::hangul(c)) {
                self.ime_commit = Some(Instant::now());
            }
            keys::by_position(k)
        } else {
            k
        };
        if self.modal.is_some() {
            return self.modal_key(core, k);
        }
        if self.prefix {
            self.prefix = false;
            if self.keys.prefix.matches(&k) {
                return self.send_key(core, &k);
            }
            if let KeyCode::Char(d @ '1'..='9') = k.code {
                self.activate_tab(d as usize - '1' as usize);
                return;
            }
            if k.code == KeyCode::Esc {
                return;
            }
            match self.keys.action(true, &k) {
                Some(a) => self.action(core, a),
                None => self.say(format!(
                    "No shortcut on {} — {} shows them",
                    keys::Key {
                        code: k.code,
                        mods: k.modifiers
                    }
                    .label(),
                    self.keys.label(Action::Help)
                )),
            }
            return;
        }
        if self.keys.prefix.matches(&k) {
            self.prefix = true;
            return;
        }
        if let Some(a) = self.keys.action(false, &k) {
            return self.action(core, a);
        }
        if self.in_sidebar {
            return self.sidebar_key(core, k);
        }
        self.send_key(core, &k);
    }

    fn action(&mut self, core: &Core, a: Action) {
        self.flush_typed(core);
        let current = self.current().map(Agent::id);
        match a {
            Action::DockPane => self.start_dock(tabs::Carry::Pane(self.focused())),
            Action::DockTab => {
                if let Some(tabs) = self.tabs() {
                    self.start_dock(tabs::Carry::Tab(tabs.tab().id.clone()));
                }
            }
            Action::WebQr => {
                let docs = crate::web::docs::Config::load().listen.is_some();
                self.modal = Some(Modal::WebQr(
                    crate::web::qr::issue(core, docs).map_err(|error| format!("{error:#}")),
                ));
            }
            Action::OpenDocumentBrowser => {
                let doc = self
                    .doc_shown_in(self.focused())
                    .map(|d| Id::new(&d.machine, &d.id));
                if let Some(doc) = doc {
                    self.document_browser(&doc);
                } else {
                    self.say("Select a document cell first");
                }
            }
            Action::NewTab => match self.project.clone() {
                Some(p) => self.new_tab(core, &p),
                None => self.project_form(),
            },
            Action::NewShell => match self.project.clone() {
                Some(p) => self.new_shell(core, &p),
                None => self.project_form(),
            },
            Action::NewProject => self.project_form(),
            Action::NextTab | Action::PrevTab => self.step_tab(a == Action::NextTab),
            Action::RenameTab => {
                if let Some(t) = self.tabs().map(|t| t.active) {
                    self.rename_modal(t);
                }
            }
            Action::MoveTabLeft | Action::MoveTabRight => {
                let left = a == Action::MoveTabLeft;
                self.manual_tab(self.tabs().map_or(0, |t| t.active));
                if let Some(tabs) = self.project.as_ref().and_then(|p| self.tabs.get_mut(p)) {
                    let at = tabs.active;
                    let to = if left {
                        at.checked_sub(1)
                    } else {
                        Some(at + 1)
                    };
                    if let Some(to) = to.filter(|to| *to < tabs.list.len()) {
                        tabs.move_tab(at, to);
                    }
                }
            }
            Action::AgentMenu => {
                if self.in_sidebar {
                    match self.side_rows().get(self.side_sel).cloned() {
                        Some(SideRow::Project(p)) => self.project_menu(p, 1, 1),
                        Some(SideRow::Agent(a)) => self.agent_menu(&a, 1, 1),
                        Some(SideRow::Doc(d)) => self.doc_menu(d, 1, 1),
                        _ => self.project_manager(),
                    }
                    return;
                }
                let cell = self.focused();
                if self.doc_shown_in(cell).is_some() {
                    let x = if self.sidebar { self.sidebar_w + 1 } else { 0 };
                    self.cell_menu(cell, x, 1);
                } else if let Some(c) = current {
                    let x = if self.sidebar { self.sidebar_w + 1 } else { 0 };
                    self.agent_menu(&c, x, 1);
                }
            }
            Action::StopAgent => {
                if let Some(c) = current {
                    self.confirm_stop(&c);
                }
            }
            Action::RestartAgent => {
                if let Some(c) = current {
                    self.run_act(core, Act::Restart(c));
                }
            }
            Action::ToggleSidebar => self.sidebar = !self.sidebar,
            Action::FocusSidebar => {
                self.sidebar = true;
                self.in_sidebar = true;
                let rows = self.side_rows();
                self.side_sel = current
                    .and_then(|c| {
                        rows.iter()
                            .position(|r| matches!(r, SideRow::Agent(n) if *n == c))
                    })
                    .unwrap_or_else(|| rows.iter().position(SideRow::selectable).unwrap_or(0));
            }
            Action::Theme => {
                let (w, h) = (
                    self.term.x + self.term.width,
                    self.term.y + self.term.height,
                );
                self.theme_menu(w.saturating_sub(70), h.saturating_sub(10));
            }
            Action::Help => self.modal = Some(Modal::Help),
            Action::Detach => self.quit = true,
            Action::ImagePaste if !self.in_sidebar => self.image_paste(core),
            Action::ImagePaste => {}
            Action::SplitRight => self.split_terminal(core, Dir::Right),
            Action::SplitDown => self.split_terminal(core, Dir::Down),
            Action::CloseCell => self.close_cell(),
            Action::FocusLeft => self.move_focus(Side::Left),
            Action::FocusRight => self.move_focus(Side::Right),
            Action::FocusUp => self.move_focus(Side::Up),
            Action::FocusDown => self.move_focus(Side::Down),
            Action::ResizeLeft => self.resize_cell(Side::Left),
            Action::ResizeRight => self.resize_cell(Side::Right),
            Action::ResizeUp => self.resize_cell(Side::Up),
            Action::ResizeDown => self.resize_cell(Side::Down),
            Action::SwapPrev => self.swap_cell(false),
            Action::SwapNext => self.swap_cell(true),
            Action::Zoom => self.zoom_cell(),
        }
    }

    fn side_rows(&self) -> Vec<SideRow> {
        let mut rows = vec![];
        for m in &self.machines {
            if self.multi() {
                rows.push(SideRow::MachineRule);
                rows.push(SideRow::Machine(m.id.clone()));
                if self.collapsed_machines.contains(&m.id) {
                    continue;
                }
            }
            if let Some(why) = m.unusable().filter(|_| !m.is_local()) {
                let said = match (why == "connecting", m.away_since()) {
                    (true, None) => "connecting…".into(),
                    (_, Some(at)) => format!("away since {at} · retrying"),
                    (false, None) => "away · retrying".into(),
                };
                // In words, whole: on two rows when the sidebar is too narrow for one.
                match said.split_once(" · ") {
                    Some((a, b)) if said.chars().count() + 7 > usize::from(self.sidebar_w) => {
                        rows.push(SideRow::Note(a.into()));
                        rows.push(SideRow::Note(b.into()));
                    }
                    _ => rows.push(SideRow::Note(said)),
                }
            } else if self.multi() && m.is_local() && m.loaded && !m.connected {
                rows.push(SideRow::Note("no pctl server here".into()));
            }
            rows.push(SideRow::Memory(m.id.clone()));
            let mut first_project = true;
            for (p, _) in self.ordered_projects(m) {
                let pid = Id::new(&m.id, p);
                if self.projects.hidden(&pid) {
                    continue;
                }
                if !first_project {
                    rows.push(SideRow::ProjectRule);
                }
                first_project = false;
                rows.push(SideRow::Project(pid.clone()));
                let gone = m.gone_projects.contains(p);
                if !self.collapsed.contains(&pid) {
                    if let Some(main) = self.main_elsewhere(&pid) {
                        rows.push(SideRow::MainAt(main));
                    }
                    let mut agents = self.project_agents(&pid);
                    agents.sort_by_key(|a| place::Role::of(a) != place::Role::Main);
                    // Running sessions and the main; the stopped ones fold into one row.
                    // A shell that was exited is closing: it goes without a stop over in the fold.
                    agents.retain(|a| !self.is_leaving(a));
                    let (stopped, listed): (Vec<_>, Vec<_>) = agents
                        .into_iter()
                        .partition(|a| a.ended() && place::Role::of(a) != place::Role::Main);
                    for a in listed {
                        rows.push(SideRow::Agent(a.id()));
                    }
                    if !stopped.is_empty() {
                        rows.push(SideRow::Stopped(pid.clone(), stopped.len()));
                        if self.open_stopped.contains(&pid) {
                            rows.extend(stopped.iter().map(|a| SideRow::Agent(a.id())));
                        }
                    }
                    // Each session's newest one if unread, and those a cell shows now: a read one
                    // leaves with its cell (the Gallery keeps every one).
                    let now = crate::now();
                    for (_, d) in self.docs.iter().enumerate().filter(|(i, d)| {
                        d.machine == m.id
                            && &d.project == p
                            && (unread_in_sidebar(*i, &self.docs, now)
                                || self.doc_in_cell(&Id::new(&d.machine, &d.id)))
                    }) {
                        rows.push(SideRow::Doc(Id::new(&d.machine, &d.id)));
                    }
                    if gone {
                        rows.push(SideRow::Remove(pid));
                    }
                } else if gone {
                    rows.push(SideRow::Remove(pid));
                }
            }
        }
        rows
    }
    /// The main of the project of the same name on another computer, when this one has none.
    fn main_elsewhere(&self, project: &Id) -> Option<Id> {
        let main = |a: &&Agent| place::Role::of(a) == place::Role::Main;
        if self.project_agents(project).iter().any(main) {
            return None;
        }
        self.agents
            .iter()
            .filter(|a| a.project == project.name && a.machine != project.machine && !a.viewer)
            .find(main)
            .map(Agent::id)
    }
    fn clamp_side_selection(&mut self, rows: &[SideRow]) {
        let at = self.side_sel.min(rows.len().saturating_sub(1));
        self.side_sel = (at..rows.len())
            .find(|&i| rows[i].selectable())
            .or_else(|| (0..at).rev().find(|&i| rows[i].selectable()))
            .unwrap_or(0);
    }
    fn sidebar_key(&mut self, core: &Core, k: KeyEvent) {
        let rows = self.side_rows();
        // Rows go away under the selection when sessions end elsewhere.
        self.clamp_side_selection(&rows);
        match k.code {
            KeyCode::Up => {
                if let Some(i) = (0..self.side_sel).rev().find(|&i| rows[i].selectable()) {
                    self.side_sel = i;
                }
            }
            KeyCode::Down => {
                if let Some(i) = (self.side_sel + 1..rows.len()).find(|&i| rows[i].selectable()) {
                    self.side_sel = i;
                }
            }
            KeyCode::Esc | KeyCode::Right => self.in_sidebar = false,
            KeyCode::Left => match rows.get(self.side_sel) {
                Some(SideRow::Project(p)) => {
                    self.collapsed.insert(p.clone());
                }
                Some(SideRow::Machine(m)) => {
                    self.collapsed_machines.insert(m.clone());
                }
                _ => {}
            },
            KeyCode::Enter => match rows.get(self.side_sel).cloned() {
                Some(SideRow::Machine(m)) => self.click_machine(&m),
                Some(SideRow::Memory(m)) => self.open_memory(&m),
                Some(SideRow::Project(p)) => self.click_project(&p),
                Some(SideRow::Agent(a) | SideRow::MainAt(a)) => {
                    self.open_agent(&a);
                    self.in_sidebar = false;
                }
                Some(SideRow::Doc(d)) => {
                    self.open_doc(core, &d);
                    self.in_sidebar = false;
                }
                Some(SideRow::Remove(p)) => self.confirm_project_remove(p),
                Some(SideRow::Stopped(p, _)) => self.toggle_stopped(&p),
                Some(SideRow::MachineRule | SideRow::ProjectRule | SideRow::Note(_)) | None => {}
            },
            _ => {}
        }
    }
    fn click_project(&mut self, p: &Id) {
        if self.project.as_ref() == Some(p) && !self.collapsed.contains(p) {
            self.collapsed.insert(p.clone());
        } else {
            self.collapsed.remove(p);
            self.set_project(Some(p.clone()));
            self.recapture();
        }
    }
    /// Put back what the first click of a double-click on a project or agent row did, so the menu
    /// opens where the person was, as a right-click's does.
    fn undo_click(&mut self, h: &Hit) {
        let Some((_, before, folded)) = self.click_undo.take().filter(|(q, ..)| q == h) else {
            return;
        };
        if let Hit::Project(p) = h {
            if folded {
                self.collapsed.insert(p.clone());
            } else {
                self.collapsed.remove(p);
            }
        }
        if self.project != before {
            self.set_project(before);
            self.recapture();
        }
    }
    fn toggle_stopped(&mut self, p: &Id) {
        if !self.open_stopped.remove(p) {
            self.open_stopped.insert(p.clone());
        }
    }
    fn click_machine(&mut self, m: &str) {
        if !self.collapsed_machines.remove(m) {
            self.collapsed_machines.insert(m.to_string());
        }
    }

    fn mouse(&mut self, core: &Core, m: MouseEvent) {
        if self.modal.is_some() {
            self.cancel_dock();
            self.stop_pane_gesture();
        }
        // A wheel tick joins the keys before it (it goes to the same agent or flushes them in
        // `queue`); anything else sends them first.
        if !matches!(
            m.kind,
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
        ) {
            self.flush_typed(core);
        }
        let hit = self
            .hits
            .iter()
            .rev()
            .find(|(r, _)| {
                m.column >= r.x
                    && m.column < r.x + r.width
                    && m.row >= r.y
                    && m.row < r.y + r.height
            })
            .map(|(_, h)| h.clone());
        if matches!(self.modal, Some(Modal::Menu { .. }))
            && matches!(m.kind, MouseEventKind::Down(_))
        {
            if !matches!(
                hit,
                Some(Hit::Menu(..) | Hit::MenuMark(..) | Hit::MenuFrame)
            ) {
                self.modal = None;
                self.menu_parents.clear();
                self.sel = None;
                self.press = None;
                return;
            }
            if !matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) {
                return;
            }
        }
        if self.dock_mouse(m) {
            return;
        }
        if self.modal.is_none() && self.mouse_in_doc(core, &m, hit.as_ref()) {
            return;
        }
        if self.terminal_mouse(core, &m, hit.as_ref()) {
            return;
        }
        // The wheel scrolls a page drawn in the cell under the pointer.
        if let (Some(Hit::Pane(id)), MouseEventKind::ScrollUp | MouseEventKind::ScrollDown) =
            (&hit, m.kind)
        {
            let by = if m.kind == MouseEventKind::ScrollUp {
                -3
            } else {
                3
            };
            if self.modal.is_none()
                && (self.live_wheel(*id, m.column, m.row, by)
                    || self.scroll_page(*id, gfx::Scroll::Rows(by)))
            {
                return;
            }
        }
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.stop_pane_gesture();
                self.sel = None; // a click anywhere else clears the last selection
                self.press = None;
                let in_modal = matches!(
                    hit,
                    Some(
                        Hit::Menu(..)
                            | Hit::MenuMark(..)
                            | Hit::MenuFrame
                            | Hit::Field(..)
                            | Hit::RenameText(..)
                            | Hit::Choice(..)
                            | Hit::Submit
                            | Hit::Cancel
                            | Hit::Browse
                    )
                );
                match self.modal {
                    // An open box takes every click: nothing behind it reacts.
                    Some(Modal::Menu { .. } | Modal::Help | Modal::WebQr(Ok(_))) if !in_modal => {
                        self.modal = None;
                        self.menu_parents.clear();
                    }
                    Some(_) if !in_modal => {}
                    _ => {
                        if let Some(h) = hit {
                            // A double-click on an agent or its tab opens its menu, like a
                            // right-click: some terminals (MATE Terminal) keep the right button.
                            let double = matches!(
                                h,
                                Hit::Project(_)
                                    | Hit::Agent(_)
                                    | Hit::Doc(_)
                                    | Hit::Tab(_)
                                    | Hit::Title(_)
                            ) && self.last_click.as_ref().is_some_and(|(t, last)| {
                                *last == h && t.elapsed() < Duration::from_millis(400)
                            });
                            self.last_click = (!double).then(|| (Instant::now(), h.clone()));
                            match h {
                                // A double-click on a project or an agent opens its menu, like a
                                // right-click (MATE Terminal keeps the right button); its first
                                // click is undone, so another project's agent can be shown here.
                                Hit::Project(p) if double => {
                                    self.undo_click(&Hit::Project(p.clone()));
                                    self.project_menu(p, m.column, m.row)
                                }
                                Hit::Agent(a) if double => {
                                    self.undo_click(&Hit::Agent(a.clone()));
                                    self.agent_menu(&a, m.column, m.row)
                                }
                                Hit::Project(_) | Hit::Agent(_) => {
                                    let folded =
                                        matches!(&h, Hit::Project(p) if self.collapsed.contains(p));
                                    self.click_undo =
                                        Some((h.clone(), self.project.clone(), folded));
                                    self.click(core, h);
                                }
                                Hit::Doc(d) if double => self.doc_menu(d, m.column, m.row),
                                Hit::Tab(t) if double => self.tab_menu(t, m.column, m.row),
                                // A tab label carries its whole group; title rows carry one pane.
                                Hit::Tab(t) => {
                                    self.click(core, Hit::Tab(t));
                                    if let Some(tab) = self.tabs().and_then(|tabs| tabs.list.get(t))
                                    {
                                        self.pick_dock(tabs::Carry::Tab(tab.id.clone()), m);
                                    }
                                }
                                // A press in a cell focuses it and starts a selection there; the
                                // drag below extends it and the release copies it.
                                Hit::Pane(id) => {
                                    // The first click on a cell only focuses it.
                                    let had = self.focused() == id && !self.in_sidebar;
                                    self.focus_pane(id);
                                    // A page drawn there takes the click itself.
                                    if self.page_click(core, id, m.column, m.row) {
                                        return;
                                    }
                                    if self.covered_pane_text(id, m.column, m.row) {
                                        return;
                                    }
                                    if !self.begin_reading(core, id) {
                                        return;
                                    }
                                    let at = self.selection_at(id, m.column, m.row);
                                    self.sel = Some((id, at, at));
                                    self.pane_gesture =
                                        Some(reading::Gesture::selection(id, m.column, m.row));
                                    self.press = had.then_some(id);
                                    self.picked = false;
                                    self.pick_in_cell(id, at, m.column, m.row);
                                }
                                Hit::Title(id) if double => {
                                    self.focus_pane(id);
                                    self.cell_menu(id, m.column, m.row)
                                }
                                Hit::Title(id) => {
                                    self.focus_pane(id);
                                    self.pick_dock(tabs::Carry::Pane(id), m);
                                }
                                Hit::CellMenu(id) => {
                                    self.focus_pane(id);
                                    self.cell_menu(id, m.column.saturating_sub(10), m.row + 1)
                                }
                                Hit::Divider(d) => self.dragging = Some((d, false)),
                                Hit::Field(n, x, skip) => {
                                    self.text_click(Some(n), m.column.checked_sub(x), skip)
                                }
                                Hit::RenameText(x, skip) => {
                                    self.text_click(None, m.column.checked_sub(x), skip)
                                }
                                h => self.click(core, h),
                            }
                        }
                    }
                }
            }
            // A middle click in a cell pastes into the program there, as a terminal does: PRIMARY
            // on Linux (the clipboard when it is empty), the clipboard on macOS. The app does not pass
            // the middle button on to the program (agents' screens ignore it), so it is always a paste;
            // Shift+middle still reaches the terminal.
            MouseEventKind::Down(MouseButton::Middle) if self.modal.is_none() => {
                if let Some(Hit::Pane(id)) = hit {
                    self.focus_pane(id);
                    match clipboard::read_text() {
                        Ok(Some(text)) => self.paste(core, &text),
                        Ok(None) => self.say("Nothing to paste"),
                        Err(e) => self.say(format!("Could not paste: {e:#}")),
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Right) if self.modal.is_none() => match hit {
                Some(Hit::Doc(d)) => self.doc_menu(d, m.column, m.row),
                Some(Hit::Agent(a)) => self.agent_menu(&a, m.column, m.row),
                Some(Hit::Tab(t)) => self.tab_menu(t, m.column, m.row),
                Some(Hit::Title(id) | Hit::CloseCell(id) | Hit::CellMenu(id) | Hit::Pane(id)) => {
                    self.focus_pane(id);
                    self.cell_menu(id, m.column, m.row)
                }
                Some(Hit::Project(p) | Hit::NewTab(p) | Hit::NewShell(p)) => {
                    self.project_menu(p, m.column, m.row);
                }
                Some(Hit::Machine(id)) if self.mach(&id).is_some_and(|m| !m.is_local()) => {
                    self.modal = Some(Modal::Menu {
                        title: self.label(&id),
                        items: vec![("Reconnect".into(), Act::Reconnect(id))],
                        x: m.column,
                        y: m.row,
                        sel: 0,
                    })
                }
                _ => {}
            },
            MouseEventKind::Drag(MouseButton::Left) if self.drag => {
                self.sidebar_w = m.column.clamp(16, 60);
            }
            MouseEventKind::Drag(MouseButton::Left) if self.dragging.is_some() => {
                if let Some((d, moved)) = &mut self.dragging {
                    *moved = true;
                    let (path, ratio) = (d.path.clone(), d.ratio_at(m.column, m.row));
                    self.tree_mut().set_ratio(&path, ratio);
                    self.manual_tab(self.tabs().map_or(0, |t| t.active));
                    self.laid_out();
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                self.press = None;
                if let Some((id, a, _)) = self.sel {
                    let b = self.selection_at(id, m.column, m.row);
                    self.sel = Some((id, a, b));
                }
            }
            MouseEventKind::Up(button) => {
                if let Some((id, _, _)) = self.sel
                    && !self.reading_valid(id)
                {
                    self.invalidate_reading(id);
                    return;
                }
                let plain = self.plain_pane_click() && !self.picked;
                let press = self.press.take();
                self.stop_pane_gesture();
                self.drag = false;
                // A press and release in the same place of the focused cell is a click for the
                // program there; a drag (the selection differs) stays the app's copy.
                if button == MouseButton::Left
                    && !self.picked
                    && let (Some(id), Some((sid, a, b))) = (press, self.sel)
                    && sid == id
                    && a == b
                {
                    self.click_through(core, id, self.click_cell(id, a));
                    if let Some(p) = self.panes.get_mut(&id) {
                        p.reading = None;
                    }
                }
                if plain && let Some((id, _, _)) = self.sel {
                    self.panes.get_mut(&id).unwrap().reading = None;
                    self.sel = None;
                }
                // A press on a divider that never moved is a click on the cell under it.
                if let Some((_, false)) = self.dragging.take()
                    && let Some(i) = self.tree().geometry(self.term).cell_at(m.column, m.row)
                {
                    self.focus_index(i);
                }
                let picked = std::mem::take(&mut self.picked);
                self.copy_selection(picked);
            }
            // A full-screen program (most agents) has no tmux history to scroll: the wheel is its
            // own, as a mouse event where it reads the mouse, else as arrow keys like a terminal.
            // It goes to the cell under the pointer, whichever cell has the focus.
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if self.modal.is_none()
                    && m.column >= self.side_area.x
                    && m.column < self.side_area.x + self.side_area.width
                    && m.row >= self.side_area.y
                    && m.row < self.side_area.y + self.side_area.height =>
            {
                self.side_off = if m.kind == MouseEventKind::ScrollUp {
                    self.side_off.saturating_sub(2)
                } else {
                    (self.side_off + 2).min(self.side_max)
                };
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown if matches!(hit, Some(Hit::Pane(id)) if self.panes.get(&id).is_some_and(|p| p.view.alt && p.view.scroll == 0)) =>
            {
                self.sel = None;
                if let Some(Hit::Pane(id)) = hit
                    && let Some(a) = self.agent_in(id).filter(|a| a.running()).cloned()
                {
                    let (row, col) = self.cell_at(id, m.column, m.row);
                    let up = m.kind == MouseEventKind::ScrollUp;
                    let (mouse, sgr) = self
                        .panes
                        .get(&id)
                        .map_or((false, false), |p| (p.view.mouse, p.view.sgr));
                    for (lit, key) in wheel_input(up, col, row, mouse, sgr) {
                        self.queue_input(core, a.clone(), lit, key, false);
                    }
                    self.wheel_at = Some(Instant::now());
                    self.wheel_frame = if a.machine.is_empty() {
                        WHEEL_FRAME
                    } else {
                        // The bridge already paces changed screens. A second frame limit here
                        // drops positions when network jitter brings two screens close together.
                        Duration::ZERO
                    };
                }
            }
            MouseEventKind::ScrollUp => {
                if let Some(Hit::Pane(id)) = hit {
                    self.sel = None;
                    let scroll = self.view(id).scroll.saturating_add(3);
                    self.scroll_to(id, scroll);
                }
            }
            MouseEventKind::ScrollDown => {
                if let Some(Hit::Pane(id)) = hit {
                    self.sel = None;
                    let scroll = self.view(id).scroll.saturating_sub(3);
                    self.scroll_to(id, scroll);
                }
            }
            _ => {}
        }
    }
    /// A left press in a cell: the second press in a row takes the word under it (copied on
    /// release, as a drag is), or opens the cell's menu where there is no text; the third takes
    /// the whole row. In a cell whose program reads the mouse (Claude Code, Codex) a single click
    /// still goes to the program (`click_through`), and an empty spot opens no menu: its own copy
    /// would never reach the clipboard.
    fn pick_in_cell(&mut self, id: u32, at: reading::Cell, column: u16, row: u16) {
        let n = self.count_click(id, at);
        let Some(p) = self.panes.get(&id) else {
            return;
        };
        let mouse = p.view.mouse;
        let line = p
            .reading
            .as_ref()
            .map_or(&p.view.rows, |r| r.rows.as_ref())
            .get(at.0);
        let span = line.and_then(term::text_span);
        match n {
            2 => match line.and_then(|l| term::word_at(l, at.1)) {
                Some((a, b)) => {
                    self.sel = Some((id, (at.0, a), (at.0, b)));
                    self.picked = true;
                }
                // No text under the point: past the end of a line or below the output.
                None if !mouse && span.is_none_or(|(_, end)| at.1 > end) => {
                    self.sel = None;
                    self.cell_menu(id, column, row);
                }
                None => {}
            },
            3 => {
                if let Some((_, end)) = span {
                    self.sel = Some((id, (at.0, 0), (at.0, end)));
                    self.picked = true;
                }
            }
            _ => {}
        }
    }
    /// A left press in cell `id` at `at`: how many in a row it makes (1 to 3), when they come
    /// within 400 ms on the same row, a column apart at most.
    fn count_click(&mut self, id: u32, at: reading::Cell) -> u8 {
        let now = Instant::now();
        let n = match self.clicks {
            Some((t, cell, (r, c), n))
                if cell == id
                    && r == at.0
                    && c.abs_diff(at.1) <= 1
                    && now.duration_since(t) < Duration::from_millis(400) =>
            {
                n % 3 + 1
            }
            _ => 1,
        };
        self.clicks = Some((now, id, at, n));
        n
    }
    /// A document cell takes the mouse that starts in it (a press, a drag that goes on, the wheel):
    /// the reader selects and scrolls in its own text. Whether it was one of those.
    fn mouse_in_doc(&mut self, core: &Core, m: &MouseEvent, hit: Option<&Hit>) -> bool {
        let over = match hit {
            Some(Hit::Pane(id)) if self.is_doc_cell(*id) => Some(*id),
            _ => None,
        };
        let pressing = self.visible().into_iter().find(|id| {
            self.panes
                .get(id)
                .and_then(|p| p.doc.as_ref())
                .is_some_and(|d| d.pressing)
        });
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) if over.is_some() => {
                let id = over.unwrap_or_default();
                self.sel = None;
                self.press = None;
                self.focus_pane(id);
                // A double-click where the document has no text opens the cell's menu, as in any
                // cell (MATE Terminal keeps the right button); the reader never sees it.
                let inner = self.panes.get(&id).map(|p| p.inner).unwrap_or_default();
                let at = (
                    m.row.saturating_sub(inner.y),
                    m.column.saturating_sub(inner.x),
                );
                if self.count_click(id, (usize::from(at.0), usize::from(at.1))) == 2 {
                    if self.navigator_in(id).is_some_and(|r| r.in_side(at.1, at.0)) {
                        return true;
                    }
                    if self.doc_empty_spot(id, at) {
                        self.cell_menu(id, m.column, m.row);
                        return true;
                    }
                }
                self.doc_mouse(core, id, *m);
                true
            }
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
                if pressing.is_some() =>
            {
                self.doc_mouse(core, pressing.unwrap_or_default(), *m);
                true
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown if over.is_some() => {
                self.doc_mouse(core, over.unwrap_or_default(), *m);
                true
            }
            _ => false,
        }
    }
    fn click(&mut self, core: &Core, h: Hit) {
        match h {
            Hit::Machine(m) => self.click_machine(&m),
            Hit::Memory(m) => self.open_memory(&m),
            Hit::Project(p) => self.click_project(&p),
            Hit::Agent(a) => {
                self.open_agent(&a);
                self.in_sidebar = false;
            }
            Hit::Tab(t) => {
                self.activate_tab(t);
                self.in_sidebar = false;
            }
            Hit::Doc(d) => {
                self.open_doc(core, &d);
                self.in_sidebar = false;
            }
            Hit::Stopped(p) => self.toggle_stopped(&p),
            Hit::CloseCell(id) => self.close_pane(id),
            Hit::CellMenu(_) => {}
            Hit::RemoveProject(p) => self.confirm_project_remove(p),
            Hit::NewTab(p) => self.new_tab(core, &p),
            Hit::NewShell(p) => self.new_shell(core, &p),
            Hit::NewProject => self.project_form(),
            Hit::ManageProjects => self.project_manager(),
            Hit::Pane(id) | Hit::Title(id) => self.focus_pane(id),
            Hit::Divider(_) => {}
            Hit::Help => self.modal = Some(Modal::Help),
            Hit::Theme => {
                let (w, h) = (
                    self.term.x + self.term.width,
                    self.term.y + self.term.height,
                );
                self.theme_menu(w.saturating_sub(70), h.saturating_sub(9));
            }
            Hit::Detach => self.quit = true,
            Hit::Start(a) => self.run_act(core, Act::Start(a, false)),
            Hit::ExitShell(a) => self.exit_to_shell(core, &a),
            Hit::SidebarEdge => self.drag = true,
            Hit::SideMore(up) => {
                let page = (self.side_area.height as usize).saturating_sub(3).max(1);
                self.side_off = if up {
                    self.side_off.saturating_sub(page)
                } else {
                    (self.side_off + page).min(self.side_max)
                };
            }
            Hit::Menu(level, i) => {
                if level > self.menu_parents.len() {
                    return;
                }
                if level < self.menu_parents.len() {
                    self.modal = Some(self.menu_parents.remove(level));
                    self.menu_parents.truncate(level);
                }
                self.menu_pick(core, i);
            }
            Hit::MenuMark(level, i) => {
                if level > self.menu_parents.len() {
                    return;
                }
                if level < self.menu_parents.len() {
                    self.modal = Some(self.menu_parents.remove(level));
                    self.menu_parents.truncate(level);
                }
                let mark = match &mut self.modal {
                    Some(Modal::Menu { items, sel, .. }) => {
                        *sel = i.min(items.len().saturating_sub(1));
                        items.get(i).and_then(|(_, act)| Self::menu_mark(act))
                    }
                    _ => None,
                };
                if let Some(mark) = mark {
                    self.menu_do(core, mark);
                }
            }
            Hit::MenuFrame => {}
            // Placed by the mouse, which knows the column (`text_click`).
            Hit::Field(..) | Hit::RenameText(..) => {}
            Hit::Choice(i, j) => {
                if let Some(Modal::Form(f)) = &mut self.modal {
                    f.focus = i;
                    f.fields[i].value = f.fields[i].choices[j].to_string();
                }
            }
            Hit::Submit => match self.modal {
                Some(Modal::Rename { .. }) => self.apply_rename(),
                Some(Modal::Confirm { .. }) => {
                    if let Some(Modal::Confirm { act, .. }) = self.modal.take() {
                        self.run_act(core, act);
                    }
                }
                _ => self.submit(core),
            },
            Hit::Cancel => self.modal = None,
            Hit::Browse => self.browse_folder(core),
            Hit::BrowseDoc(cell) => {
                self.focus_pane(cell);
                self.browse_card(cell);
            }
        }
    }

    /// The menu of a cell's title row. The cell has the focus, so the cell commands act on it.
    /// The menu of a document row in the sidebar.
    fn doc_menu(&mut self, d: Id, x: u16, y: u16) {
        self.modal = Some(Modal::Menu {
            title: "Document".into(),
            items: vec![
                ("Open in browser".into(), Act::DocumentBrowser(d.clone())),
                ("Done (remove from list)".into(), Act::DocDone(d)),
            ],
            x,
            y,
            sel: 0,
        });
    }
    /// The menu of a card: what its item can do, and closing the cell.
    fn item_menu(&mut self, id: u32, x: u16, y: u16) {
        let source = self.active_media(id).map(|(_, s)| s);
        let item = source.as_ref().and_then(|s| s.shown()).cloned();
        let label = |text: &str, key: &str| format!("{text}   {key}");
        let mut items = vec![];
        if let Some(d) = &item {
            if d.kind == "pdf" && d.card() {
                // A PDF is drawn by the app; a card's Enter is the viewer.
                items.push((
                    label("Open in a viewer", "Enter"),
                    Act::Item(ItemAct::Browser),
                ));
            } else {
                items.push((
                    label(&format!("Open in {}", gallery::opens_in(&d.kind)), "Enter"),
                    Act::Item(ItemAct::Open),
                ));
            }
            if d.kind == "document" {
                items.push((label("Open in browser", "o"), Act::Item(ItemAct::Browser)));
            }
            if d.kind == "page"
                && self.media_body_visible(id)
                && self.gfx.pictures()
                && self.can_live(&d.machine)
                && !self.live_typing(id)
            {
                items.push(("Use the page here".to_string(), Act::Item(ItemAct::Live)));
            }
        }
        if let Some(source) = source.as_ref().filter(|s| s.shown().is_none()) {
            if matches!(source.kind(), "page" | "pdf") {
                items.push(("Open original".into(), Act::Item(ItemAct::Browser)));
            }
            if source.kind() == "page"
                && self.media_body_visible(id)
                && self.gfx.pictures()
                && self.can_live(source.machine())
                && !self.live_typing(id)
            {
                items.push(("Use the page here".into(), Act::Item(ItemAct::Live)));
            }
        }
        items.push((
            label("Close cell", &self.keys.label(Action::CloseCell)),
            Act::Cell(Action::CloseCell),
        ));
        self.modal = Some(Modal::Menu {
            title: item.map_or_else(|| "Item".to_string(), |d| d.title),
            items,
            x,
            y,
            sel: 0,
        });
    }
    fn cell_menu(&mut self, id: u32, x: u16, y: u16) {
        if !self.panes.contains_key(&id) {
            return;
        }
        if self.active_media(id).is_some() {
            return self.item_menu(id, x, y);
        }
        let reader = self.is_doc_cell(id) || self.doc_shown_in(id).is_some();
        let title = match self.agent_in(id) {
            _ if reader => self
                .panes
                .get(&id)
                .and_then(|p| p.doc.as_ref())
                .map(|d| d.title.clone())
                .or_else(|| self.doc_shown_in(id).map(|d| d.title.clone()))
                .unwrap_or_else(|| "Document".into()),
            Some(a) => a.name.clone(),
            None => "Cell".to_string(),
        };
        let label = |text: &str, action: Action| format!("{text}   {}", self.keys.label(action));
        let mut items = vec![];
        if reader {
            items.push((
                label("Close (the document stays)", Action::CloseCell),
                Act::Cell(Action::CloseCell),
            ));
            if let Some(doc) = self.doc_shown_in(id) {
                items.push((
                    label("Open in browser", Action::OpenDocumentBrowser),
                    Act::DocumentBrowser(Id::new(&doc.machine, &doc.id)),
                ));
                items.push((
                    "Done (remove from list)".to_string(),
                    Act::DocDone(Id::new(&doc.machine, &doc.id)),
                ));
            }
        } else {
            items.push((
                label("Split right", Action::SplitRight),
                Act::Cell(Action::SplitRight),
            ));
            items.push((
                label("Split down", Action::SplitDown),
                Act::Cell(Action::SplitDown),
            ));
            // The tab starts in this project: the cell has the focus.
            if let Some(project) = self.project.clone() {
                items.push(("New tab".to_string(), Act::NewTab(project)));
            }
            if let Some(a) = self.agent_in(id).filter(|a| self.can_end(a)) {
                items.push(("End session…".to_string(), Act::End(a.id(), None)));
            }
            items.push((
                label("Close cell", Action::CloseCell),
                Act::Cell(Action::CloseCell),
            ));
        }
        self.modal = Some(Modal::Menu {
            title,
            items,
            x,
            y,
            sel: 0,
        });
    }
    /// The menu of a tab of the bar: pin it (agents then leave it alone) or take it off.
    fn tab_menu(&mut self, t: usize, x: u16, y: u16) {
        let Some(tab) = self.tabs().and_then(|tabs| tabs.list.get(t)) else {
            return;
        };
        let items = vec![
            ("Rename tab…".to_string(), Act::RenameTab(t)),
            ("Tidy workers".to_string(), Act::TidyWorkers),
            (
                if tab.pinned { "Unpin tab" } else { "Pin tab" }.to_string(),
                Act::PinTab(t),
            ),
            (
                "Close tab (the agents keep running)".to_string(),
                Act::CloseTab(t),
            ),
        ];
        self.modal = Some(Modal::Menu {
            title: tab.name.clone(),
            items,
            x,
            y,
            sel: 0,
        });
    }
    fn agent_menu(&mut self, id: &Id, x: u16, y: u16) {
        let Some(a) = self
            .agents
            .iter()
            .find(|a| a.machine == id.machine && a.name == id.name)
        else {
            return;
        };
        let mut items = vec![];
        // A session that quit (exited) is offered what a stopped one is: its dead pane runs nothing.
        if a.running() && !a.ended() {
            items.push((
                "Restart (same conversation)".to_string(),
                Act::Restart(a.id()),
            ));
            items.push(("Stop…".to_string(), Act::Stop(a.id(), None)));
        } else {
            items.push(("Start".to_string(), Act::Start(a.id(), false)));
            items.push((
                "Start a new conversation…".to_string(),
                Act::Start(a.id(), true),
            ));
            items.push(("Remove from the list…".to_string(), Act::Remove(a.id())));
        }
        if self.can_end(a) {
            items.push(("End session…".to_string(), Act::End(a.id(), None)));
        }
        if !a.viewer && self.mach(&a.machine).is_some_and(|m| m.can("admin_v1")) {
            items.push(("Rename…".to_string(), Act::RenameSession(a.id(), None)));
        }
        if !a.viewer
            && let Some((project, agent)) = &a.main_target
        {
            items.push((
                if a.main == Some(true) {
                    "Project main (selected)"
                } else {
                    "Set as project main"
                }
                .into(),
                Act::SetMain(a.id(), project.clone(), agent.clone()),
            ));
        }
        // The cells on screen may mix projects and computers: these two put the agent in them
        // without switching to its project, as a plain click does.
        if self.project.is_some() && self.current().is_none_or(|c| c.id() != *id) {
            items.push(("Show in this cell".to_string(), Act::ShowHere(a.id())));
            items.push(("Show beside".to_string(), Act::ShowBeside(a.id())));
        }
        // The cell commands act on the focused cell, so only the agent in it offers them.
        if self.current().is_some_and(|c| c.id() == *id) {
            let mut cell = |text: &str, action: Action| {
                items.push((
                    format!("{text} ({})", self.keys.label(action)),
                    Act::Cell(action),
                ));
            };
            cell("Split right", Action::SplitRight);
            cell("Split down", Action::SplitDown);
            cell("Zoom, and back", Action::Zoom);
            if self.tree().len() > 1 {
                cell("Close this cell", Action::CloseCell);
            }
        }
        self.modal = Some(Modal::Menu {
            title: a.name.clone(),
            items,
            x,
            y,
            sel: 0,
        });
    }
    fn menu_opens(&self, act: &Act) -> bool {
        match act {
            Act::Projects | Act::ProjectDetails(_) | Act::ProjectRow(_) | Act::FolderOpen(_) => {
                true
            }
            Act::Cell(Action::NewProject) => self.project_hosts().len() > 1,
            Act::Cell(Action::AgentMenu) => true,
            _ => false,
        }
    }
    /// What a row's mark does (a click on it, or Space on the selected row).
    fn menu_mark(act: &Act) -> Option<Act> {
        match act {
            Act::ProjectRow(p) => Some(Act::ProjectToggle(p.clone())),
            _ => None,
        }
    }
    fn menu_back(&mut self) {
        self.modal = self.menu_parents.pop();
    }
    fn menu_position(old: &Modal, new: &mut Modal) {
        if let (
            Modal::Menu { x, y, sel, .. },
            Modal::Menu {
                x: nx,
                y: ny,
                sel: ns,
                items,
                ..
            },
        ) = (old, new)
        {
            *nx = *x;
            *ny = *y;
            *ns = (*sel).min(items.len().saturating_sub(1));
        }
    }
    fn menu_pick(&mut self, core: &Core, i: usize) {
        let Some(Modal::Menu { items, sel, .. }) = &mut self.modal else {
            return;
        };
        let Some((_, act)) = items.get(i).cloned() else {
            return;
        };
        *sel = i;
        self.menu_do(core, act);
    }
    fn menu_do(&mut self, core: &Core, act: Act) {
        let refresh = matches!(
            act,
            Act::ProjectVisibility(_)
                | Act::ProjectToggle(_)
                | Act::HideProject(_)
                | Act::ProjectOrder(..)
                | Act::ProjectRecheck(_)
        );
        let projects = matches!(act, Act::Projects | Act::ProjectsBack);
        let Some(old) = self.modal.take() else { return };
        match act {
            Act::ProjectRecheck(p) => {
                let restore = match &old {
                    Modal::Menu { x, y, sel, .. } => Some((*x, *y, *sel)),
                    _ => None,
                };
                self.inspect_project(core, p, restore);
            }
            Act::Stop(a, _) => self.confirm_stop(&a),
            Act::StopProject(p) => self.confirm_project_stop(p),
            Act::Start(a, true) => self.confirm_new(&a),
            Act::End(a, _) => self.confirm_end(&a),
            Act::RenameTab(t) => self.rename_modal(t),
            Act::Remove(a) => {
                self.modal = Some(Modal::Confirm {
                    scroll: 0,
                    text: format!(
                        "Remove {} from the list? Its conversation is not deleted.",
                        a.name
                    ),
                    button: "Remove",
                    act: Act::Remove(a),
                });
            }
            other => self.run_act(core, other),
        }
        if refresh {
            if let Some(current) = &mut self.modal {
                Self::menu_position(&old, current);
            } else {
                self.modal = Some(old);
            }
            if let Some(mut current) = self.modal.take() {
                self.refresh_project_manager(&mut current);
                self.modal = Some(current);
            }
            let mut parents = std::mem::take(&mut self.menu_parents);
            for parent in &mut parents {
                self.refresh_project_manager(parent);
            }
            self.menu_parents = parents;
        } else if let Some(current @ Modal::Menu { .. }) = &mut self.modal {
            let back = projects.then(|| self.menu_parents.iter().rposition(|parent| {
                matches!((parent, &*current), (Modal::Menu{title:a,..},Modal::Menu{title:b,..}) if a==b)
            })).flatten();
            if let Some(back) = back {
                Self::menu_position(&self.menu_parents[back], current);
                self.menu_parents.truncate(back);
            } else {
                self.menu_parents.push(old);
            }
        } else {
            self.menu_parents.clear();
        }
    }
    fn theme_menu(&mut self, x: u16, y: u16) {
        // Read the theme folder again, so a file made a moment ago shows up.
        let (customs, warnings) = crate::theme::custom::load_all();
        self.customs = customs;
        if !warnings.is_empty() {
            self.say(format!("Theme files: {}", warnings.join("; ")));
        }
        let builtin = !self.custom.is_some();
        let mut items: Vec<(String, Act)> = ThemeName::ALL
            .iter()
            .map(|t| {
                let on = if builtin && *t == self.theme {
                    "●"
                } else {
                    "○"
                };
                (
                    format!("{on} {:<12} {}", t.name(), t.about()),
                    Act::Theme(*t),
                )
            })
            .collect();
        for c in &self.customs {
            let on = if self.custom.as_deref() == Some(c.name.as_str()) {
                "●"
            } else {
                "○"
            };
            items.push((
                format!("{on} {:<12} {} (yours)", c.name, c.about),
                Act::Custom(c.name.clone()),
            ));
        }
        let sel = items
            .iter()
            .position(|(t, _)| t.starts_with('●'))
            .unwrap_or(0);
        self.modal = Some(Modal::Menu {
            title: "Theme".into(),
            items,
            x,
            y,
            sel,
        });
    }
    /// Ask for a tab's new name; the box starts with the old one, which the first key replaces.
    fn rename_modal(&mut self, t: usize) {
        let seen = self.project.as_ref().map_or(0, |p| self.layout_seq(p));
        if let Some(tab) = self.tabs().and_then(|tabs| tabs.list.get(t)) {
            self.modal = Some(Modal::Rename {
                tab: tab.id.clone(),
                text: tab.name.clone(),
                at: line::END,
                fresh: true,
                seen,
            });
        }
    }
    /// A click in a text box: the field gets the keyboard, and a click on its text (`col` columns
    /// in, the box scrolled `skip`) puts the cursor there. `field` None is the tab name.
    fn text_click(&mut self, field: Option<usize>, col: Option<u16>, skip: usize) {
        match (&mut self.modal, field) {
            (Some(Modal::Form(f)), Some(n)) => {
                f.focus = n;
                let field = &mut f.fields[n];
                if let Some(col) = col.filter(|_| field.choices.is_empty()) {
                    field.at = line::at_column(&field.value, skip, col.into());
                }
            }
            (
                Some(Modal::Rename {
                    text, at, fresh, ..
                }),
                None,
            ) => {
                if let Some(col) = col {
                    *fresh = false;
                    *at = line::at_column(text, skip, col.into());
                }
            }
            _ => {}
        }
    }
    fn apply_rename(&mut self) {
        let Some(Modal::Rename {
            tab, text, seen, ..
        }) = self.modal.take()
        else {
            return;
        };
        let name: String = text.trim().chars().take(40).collect();
        if name.is_empty() {
            return;
        }
        // Made on what the person saw when the box opened: a rename another device made while it
        // was open is one this replaces, and the owner says so to that device.
        if let Some(p) = self.project.clone() {
            self.edited_on(&p, seen);
        }
        if let Some(t) = self
            .project
            .as_ref()
            .and_then(|p| self.tabs.get_mut(p))
            .and_then(|tabs| tabs.list.iter_mut().find(|t| t.id == tab))
        {
            t.name = name;
        }
    }
    /// Ending a session is offered for any session, but for the project's main only once it is
    /// stopped (a running main is stopped with Stop and kept).
    fn can_end(&self, a: &Agent) -> bool {
        !a.viewer && (place::Role::of(a) != place::Role::Main || a.ended())
    }
    fn confirm_end(&mut self, a: &Id) {
        let Some(x) = self.agents.iter().find(|x| x.id() == *a) else {
            return;
        };
        // End the run the person saw when asked, not whatever runs by the time they confirm.
        let (run, project) = (x.run.clone(), x.project.clone());
        self.modal = Some(Modal::Confirm {
            scroll: 0,
            text: format!(
                "End session {} (project {}, on {})? It stops and leaves the list. Its conversation is kept.",
                a.name,
                project,
                self.label(&a.machine)
            ),
            button: "End session",
            act: Act::End(a.clone(), run),
        });
    }
    fn confirm_stop(&mut self, a: &Id) {
        // Stop the run the person saw when asked, not whatever runs by the time they confirm.
        let run = self
            .agents
            .iter()
            .find(|x| x.machine == a.machine && x.name == a.name)
            .and_then(|x| x.run.clone());
        self.modal = Some(Modal::Confirm {
            scroll: 0,
            text: quips::stop_question(&a.name),
            button: "Stop",
            act: Act::Stop(a.clone(), run),
        });
    }
    fn confirm_new(&mut self, a: &Id) {
        self.modal = Some(Modal::Confirm {
            scroll: 0,
            text: format!(
                "Start {} in a new conversation? pctl forgets the saved one, so Start and Restart no longer resume it.",
                a.name
            ),
            button: "Start new",
            act: Act::Start(a.clone(), true),
        });
    }
    /// Do one action on an agent or project: here at once, on another computer as a request whose
    /// answer is taken up later (`finish`), so a slow or down computer never holds up the app.
    fn act_on(&mut self, core: &Core, machine: &str, req: Value, ok: String, then: Then) {
        if machine.is_empty() {
            match bridge::act_as(core, &self.actor, &req) {
                Ok(v) => {
                    let ok = said(&v, ok);
                    if !ok.is_empty() {
                        self.say(ok);
                    }
                    self.after(then);
                }
                Err(e) => {
                    if let Then::ProjectStop(p, _) = &then {
                        self.project_stop_result(p.clone(), format!("{e:#}"));
                    } else {
                        self.say(format!("{e:#}"));
                    }
                }
            }
            self.recapture();
            self.poke();
            return;
        }
        let mut op = req;
        op["op"] = json!("act");
        if let Some(rx) = self.request(machine, op, Some(ACT_WITHIN)) {
            self.tasks.push((
                rx,
                Task::Act {
                    machine: machine.into(),
                    ok,
                    then,
                },
            ));
        } else if let Then::ProjectStop(p, _) = then {
            self.project_stop_result(
                p,
                "Stop request unavailable; check the host and current sessions before trying again"
                    .into(),
            );
        } else if matches!(then, Then::ProjectOrder) {
            self.say("Project order request unavailable; refresh the owner connection");
        } else if let Some(Modal::Form(f)) = &mut self.modal {
            f.busy = false;
        }
    }
    fn run_act(&mut self, core: &Core, act: Act) {
        let (machine, req, ok) = match &act {
            Act::NewProjectOn(m) => {
                self.new_project_on(m.clone());
                return;
            }
            Act::FolderOpen(path) => {
                self.list_folder(core, path);
                return;
            }
            Act::FolderUse(path) => {
                self.folder_back(None, Some(path.clone()));
                return;
            }
            Act::Projects | Act::ProjectsBack => {
                self.project_manager();
                return;
            }
            Act::ProjectResult => {
                self.show_project_result();
                return;
            }
            Act::Documents(p) => {
                self.open_documents(p);
                self.in_sidebar = false;
                return;
            }
            Act::ProjectDetails(p) | Act::ProjectRow(p) | Act::ProjectRecheck(p) => {
                self.inspect_project(core, p.clone(), None);
                return;
            }
            Act::HideProject(p) => {
                self.hide_project(p);
                return;
            }
            Act::ProjectToggle(p) => {
                self.toggle_project(p);
                return;
            }
            Act::ProjectVisibility(p) => {
                self.toggle_project(p);
                self.project_details(p.clone(), "Reopen details to check path".into());
                return;
            }
            Act::ProjectOrder(p, project_id, up) => {
                self.move_project(core, p, project_id.as_deref(), *up);
                return;
            }
            Act::ProjectRoot(p) => {
                self.root_form(p.clone());
                return;
            }
            Act::StopProject(p) => {
                self.confirm_project_stop(p.clone());
                return;
            }
            Act::StopProjectRuns(p, runs) => {
                self.act_on(
                    core,
                    &p.machine,
                    json!({"action":"stop_project","project":p.name,"runs":runs}),
                    String::new(),
                    Then::ProjectStop(p.clone(), runs.clone()),
                );
                return;
            }
            Act::SetMain(a, project, agent) => (
                &a.machine,
                json!({"action":"project_main","project_id":project,"agent_id":agent}),
                format!("Project main: {}", a.name),
            ),
            Act::RenameProject(p, Some(name)) => {
                let then = Then::ProjectRenamed(p.clone(), Id::new(&p.machine, name));
                let req = json!({"action": "project_rename", "project": p.name, "name": name});
                let ok = format!("Renamed project {} to {name}", p.name);
                return self.act_on(core, &p.machine.clone(), req, ok, then);
            }
            Act::RenameSession(a, Some(name)) => (
                &a.machine,
                json!({"action": "session_rename", "agent": a.name, "name": name}),
                format!("Renamed {} to {name}", a.name),
            ),
            Act::RemoveProject(p, Some(seen)) => (
                &p.machine,
                json!({"action": "project_remove", "project": p.name, "sessions": seen}),
                format!("Removed project {}", p.name),
            ),
            Act::RenameProject(_, None) | Act::RenameSession(_, None) => {
                self.name_form(act.clone());
                return;
            }
            Act::RemoveProject(p, None) => {
                self.confirm_project_remove(p.clone());
                return;
            }
            Act::Restart(a) => (
                &a.machine,
                json!({"action": "restart", "agent": a.name}),
                format!("Restarted {}", a.name),
            ),
            Act::Start(a, new) => (
                &a.machine,
                json!({"action": "start", "agent": a.name, "new": new}),
                format!("Started {}", a.name),
            ),
            Act::Remove(a) => (
                &a.machine,
                json!({"action": "remove", "agent": a.name}),
                format!("Removed {}", a.name),
            ),
            Act::End(a, seen) => (
                &a.machine,
                json!({"action": "end", "agent": a.name, "run": seen}),
                format!("Ended {} (conversation kept)", a.name),
            ),
            Act::Stop(a, seen) => (
                &a.machine,
                json!({"action": "stop", "agent": a.name, "run": seen}),
                format!("Stopped {}", a.name),
            ),
            Act::NewTab(p) => {
                self.new_tab(core, p);
                return;
            }
            Act::Cell(action) => {
                self.action(core, *action);
                return;
            }
            Act::ShowHere(a) => {
                self.show_here(a);
                return;
            }
            Act::ShowBeside(a) => {
                self.show_beside(a);
                return;
            }
            Act::DocumentBrowser(d) => return self.document_browser(d),
            Act::MemoryOpen(cell, path) => {
                self.memory_go(*cell, path.clone());
                return;
            }
            Act::Item(what) => {
                let cell = self.focused();
                let source = self.active_media(cell).map(|(_, s)| s);
                if matches!(what, ItemAct::Live)
                    && source.as_ref().is_some_and(|s| s.kind() == "page")
                {
                    self.use_page_here(core, cell);
                    return;
                }
                if let Some(source) = source.as_ref().filter(|s| s.shown().is_none()) {
                    if matches!(what, ItemAct::Browser) && matches!(source.kind(), "page" | "pdf") {
                        let opened = source
                            .page(
                                core,
                                if source.kind() == "pdf" {
                                    pdf::MAX_BYTES
                                } else {
                                    page::MAX_HTML
                                },
                            )
                            .and_then(|path| {
                                if source.kind() == "pdf" {
                                    pdf::desktop_open(&path)
                                } else {
                                    crate::web::docs::open_page(&path)
                                }
                            });
                        self.say(match opened {
                            Ok(s) => s,
                            Err(e) => format!("{e:#}"),
                        });
                    }
                    return;
                }
                let item = source.and_then(|s| s.shown().cloned());

                match (what, item) {
                    (ItemAct::Open, Some(d)) => self.open_item(core, &d),
                    (ItemAct::Browser, Some(d)) if d.kind == "pdf" && d.card() => {
                        self.open_pdf_outside(core, &d)
                    }
                    (ItemAct::Browser, Some(d)) => {
                        self.document_browser(&Id::new(&d.machine, &d.id))
                    }
                    (ItemAct::Live, Some(_)) => self.use_page_here(core, cell),
                    _ => {}
                }
                return;
            }
            Act::DocDone(d) => {
                // A cell that shows it goes with it: a cell needs the document's row.
                let showing: Vec<u32> = self
                    .tree()
                    .leaves()
                    .into_iter()
                    .copied()
                    .filter(|c| {
                        self.doc_shown_in(*c)
                            .is_some_and(|x| x.machine == d.machine && x.id == d.name)
                    })
                    .collect();
                for cell in showing {
                    self.close_pane(cell);
                }
                let gone = self
                    .docs
                    .iter()
                    .find(|x| x.machine == d.machine && x.id == d.name)
                    .cloned();
                self.docs
                    .retain(|x| !(x.machine == d.machine && x.id == d.name));
                if let Some(mut gone) = gone {
                    gone.done = true;
                    self.done_docs.push(gone);
                }
                (
                    &d.machine,
                    json!({"action": "doc_done", "doc": d.name}),
                    "Removed from the list".to_string(),
                )
            }
            Act::PinTab(t) => {
                self.toggle_pin(*t);
                return;
            }
            Act::TidyWorkers => {
                if let Some(p) = self.project.clone() {
                    self.tidy_workers(core, &p);
                }
                return;
            }
            Act::RenameTab(t) => {
                self.rename_modal(*t);
                return;
            }
            Act::CloseTab(t) => {
                self.close_tab(*t);
                return;
            }
            Act::Reconnect(m) => {
                let label = self.label(m);
                if let Some(m) = self.machines.iter_mut().find(|x| &x.id == m) {
                    m.reconnect();
                }
                self.say(format!("Reconnecting {label}…"));
                return;
            }
            Act::Theme(t) => {
                let r = core.save_viewer_theme(*t).map(|_| {
                    self.theme = *t;
                    self.custom = None;
                    self.pal = t.device_palette(self.dark);
                    format!("Theme: {} — {}", t.name(), t.about())
                });
                return self.themed(r);
            }
            Act::Custom(name) => {
                let r = match self.customs.iter().find(|c| &c.name == name) {
                    Some(c) => {
                        self.pal = c.palette;
                        self.custom = Some(name.clone());
                        Ok(format!("Theme: {name} — {}", c.about))
                    }
                    None => Err(anyhow::anyhow!(
                        "theme {name} is gone from the theme folder"
                    )),
                };
                return self.themed(r);
            }
        };
        let machine = machine.clone();
        self.act_on(core, &machine, req, ok, Then::Nothing);
    }
    /// Follow this computer's choice and appearance, including when viewing a remote pane.
    fn follow_theme(&mut self, core: &Core) -> bool {
        let dark = self.appearance.as_ref().and_then(|rx| rx.try_iter().last());
        let appearance_changed = dark.is_some_and(|dark| dark != self.dark);
        if let Some(dark) = dark {
            self.dark = dark;
        }
        // A theme set elsewhere shows within a second; the file is not read on every pass.
        if !appearance_changed && self.theme_checked.elapsed() < Duration::from_secs(1) {
            return false;
        }
        self.theme_checked = Instant::now();
        match core.theme() {
            Ok(t)
                if t != self.theme
                    || (self.custom.is_none() && t.device_palette(self.dark) != self.pal) =>
            {
                self.theme = t;
                self.custom = None;
                self.pal = t.device_palette(self.dark);
                self.say(format!("Theme: {}", t.name()));
                self.recapture();
                true
            }
            _ => false,
        }
    }
    fn themed(&mut self, r: Result<String>) {
        match r {
            Ok(msg) => self.say(msg),
            Err(e) => self.say(format!("{e:#}")),
        }
        self.recapture();
        self.poke();
    }

    /// A new tab with a shell in it, like a new tab in a terminal app: the shell is a session
    /// named `<project>-bash<n>`, started in the project's folder.
    fn new_tab(&mut self, core: &Core, project: &Id) {
        self.collapsed.remove(project);
        self.set_project(Some(project.clone()));
        let name = self.tabs().map_or_else(String::new, |t| t.next_tab_name());
        let cell = self.cell_in_new_tab(project, &name);
        self.goto_cell(cell);
        self.start_terminal(core, project, Some(cell));
    }
    /// A shell where the person is: the empty cell, else beside the focused one, else (the tab
    /// holds four) a new tab.
    fn new_shell(&mut self, core: &Core, project: &Id) {
        self.collapsed.remove(project);
        self.set_project(Some(project.clone()));
        let cell = self.cell_for_person(project);
        self.goto_cell(cell);
        self.start_terminal(core, project, Some(cell));
    }
    /// Start a shell session in the project's folder; when it is there it fills `cell`.
    fn start_terminal(&mut self, core: &Core, project: &Id, cell: Option<u32>) {
        self.start_shell(core, project, cell, None);
    }
    /// The card's Exit to shell: a shell in the session's folder takes the cell that shows it.
    fn exit_to_shell(&mut self, core: &Core, id: &Id) {
        let Some(a) = self.agents.iter().find(|a| a.id() == *id).cloned() else {
            return;
        };
        let focused = self.focused();
        let cell = if self.panes.get(&focused).and_then(|p| p.agent.as_ref()) == Some(id) {
            Some(focused)
        } else {
            self.cell_of(id).map(|(_, _, c)| c)
        };
        self.start_shell(core, &a.project_id(), cell, Some(&a));
    }
    /// `from`: the session whose folder the shell starts in and whose cell it takes.
    fn start_shell(&mut self, core: &Core, project: &Id, cell: Option<u32>, from: Option<&Agent>) {
        let taken = |c: &str| {
            self.agents
                .iter()
                .any(|a| a.machine == project.machine && a.name == c)
                || self.tasks.iter().any(|(_, t)| {
                    matches!(t, Task::Act { then: Then::Terminal(_, n, _) | Then::Bash(_, n, ..), .. } if n == c)
                })
        };
        let name = place::terminal_name(&project.name, &taken);
        let mut req = json!({"action": "new_tab", "project": project.name, "name": name});
        let (ok, then) = match (from, cell) {
            (Some(a), Some(cell)) => {
                req["folder"] = json!(a.cwd);
                (
                    format!("Opened {name} in {}'s folder", a.name),
                    Then::Bash(project.clone(), name, cell, a.id()),
                )
            }
            _ => (
                format!("Opened {name}"),
                Then::Terminal(project.clone(), name, cell),
            ),
        };
        self.act_on(core, &project.machine, req, ok, then);
    }
    /// The shell the person asked for on an ended session's card is there: it takes the session's
    /// cell, with no move of the keyboard, unless the cell shows something else by now.
    fn bash_opened(&mut self, project: &Id, name: &str, cell: u32, from: &Id) {
        let a = self.listed(project, name);
        if self.panes.get(&cell).and_then(|p| p.agent.as_ref()) != Some(from) {
            return;
        }
        if let Some(t) = self.tabs.get_mut(project) {
            t.placed.remove(&from.name);
            t.placed.insert(name.to_string());
        }
        if let Some(pane) = self.panes.get_mut(&cell) {
            pane.agent = Some(a.id());
            pane.view.next = None;
        }
        self.recapture();
    }
    fn after(&mut self, then: Then) {
        match then {
            Then::Terminal(p, name, cell) => self.terminal_opened(&p, &name, cell),
            Then::Bash(p, name, cell, from) => self.bash_opened(&p, &name, cell, &from),
            Then::Doc(d) => self.doc_opened_legacy(&d),
            Then::Beside(d) => self.beside_opened_legacy(&d),
            Then::DocTab(d) => self.doc_tab_opened_legacy(&d),
            Then::ProjectStop(p, runs) => {
                let names = runs
                    .iter()
                    .map(|(n, r)| format!("{n} (run {r})"))
                    .collect::<Vec<_>>()
                    .join(", ");
                self.project_stop_result(p, format!("Stopped confirmed runs: {names}. New/replacement runs were not stopped. Directories, registration and conversations kept; no deletion requested."));
            }
            Then::ProjectRenamed(old, new) => self.project_renamed(&old, new),
            Then::ProjectAdded(p) => {
                self.collapsed.remove(&p);
                self.set_project(Some(p.clone()));
                self.poke_machine(&p.machine);
            }
            Then::Nothing | Then::ProjectOrder => {}
        }
    }
    fn document_browser(&mut self, doc: &Id) {
        let page = self
            .docs
            .iter()
            .chain(&self.done_docs)
            .find(|d| d.machine == doc.machine && d.id == doc.name && d.kind == "page")
            .map(|d| d.path.clone());
        if let Some(path) = page {
            // The page itself in Chrome (the terminal shows a picture of it): this computer's file,
            // or a copy of another computer's page with the files it names.
            if doc.machine.is_empty() {
                return self.page_opened(crate::web::docs::open_page(std::path::Path::new(&path)));
            }
            let ask = json!({"op": "doc_page_files", "doc": doc.name});
            if let Some(rx) = self.request(&doc.machine, ask, Some(ACT_WITHIN)) {
                self.tasks.push((rx, Task::Page(doc.clone())));
            }
            return;
        }
        let opened = crate::web::docs::open(&doc.machine, &doc.name);
        if opened.is_err() && !doc.machine.is_empty() {
            // No listener here: the computer that holds it gives its own address.
            let ask = json!({"op": "doc_url", "doc": doc.name});
            if let Some(rx) = self.request(&doc.machine, ask, Some(ACT_WITHIN)) {
                self.tasks.push((rx, Task::Browser(doc.machine.clone())));
            }
            return;
        }
        self.say(match opened {
            Ok(()) => "Opened document in browser".into(),
            Err(e) => format!("{e:#}"),
        });
    }

    fn page_opened(&mut self, opened: Result<String>) {
        self.say(match opened {
            Ok(said) => said,
            Err(e) => format!("{e:#}"),
        });
    }

    /// The person chose a document: it shows in a cell, in the tab on screen when there is room
    /// (else a new tab), and the keyboard goes there. Opening marks it read. Nothing here runs
    /// unless the person clicked.
    fn open_doc(&mut self, core: &Core, id: &Id) {
        let Some(d) = self
            .docs
            .iter()
            .find(|d| d.machine == id.machine && d.id == id.name)
            .cloned()
        else {
            return;
        };
        if let Some(cell) = self.doc_cell_of(id) {
            self.return_to_document(cell);
            return self.goto_cell(cell);
        }
        if d.card() {
            if let Some(cell) = self.card_cell_of(id) {
                return self.goto_cell(cell);
            }
            let project = Id::new(&d.machine, &d.project);
            self.collapsed.remove(&project);
            self.set_project(Some(project.clone()));
            let cell = self.cell_for_person(&project);
            if !self.put_card(cell, id) {
                return;
            }
            self.goto_cell(cell);
            self.mark_read(id);
            return;
        }
        if !d.native {
            return self.open_reader_program(core, d);
        }
        if let Some(cell) = self.doc_cell_of(id) {
            self.return_to_document(cell);
            return self.goto_cell(cell);
        }
        let project = Id::new(&d.machine, &d.project);
        self.collapsed.remove(&project);
        self.set_project(Some(project.clone()));
        let cell = self.cell_for_person(&project);
        if !self.put_doc(cell, &d) {
            return;
        }
        self.goto_cell(cell);
        self.mark_read(id);
        self.sel = None;
    }
    /// A file the app cannot draw as text opens in a reader program (`pctl view` converts it) on the
    /// computer that owns it, shown in a cell.
    pub(super) fn open_reader_program(&mut self, core: &Core, d: DocRow) {
        let viewer = Id::new(&d.machine, &crate::docs::viewer_name(&d.id));
        if let Some((_, _, cell)) = self.cell_of(&viewer) {
            return self.goto_cell(cell);
        }
        let req = json!({"action": "doc_open", "doc": d.id});
        let ok = if d.kind == "pdf" && d.machine.is_empty() {
            format!(
                "Opened the text of {} (no PDF renderer in this build)",
                d.title
            )
        } else if d.kind == "pdf" {
            format!(
                "Opened the text of {} (a PDF of another computer is shown as text)",
                d.title
            )
        } else {
            format!("Opened {}", d.title)
        };
        self.act_on(core, &d.machine.clone(), req, ok, Then::Doc(d));
    }
    /// The person has looked at a document: it is not new, here and on its computer.
    fn mark_read(&mut self, doc: &Id) {
        for d in self
            .docs
            .iter_mut()
            .filter(|x| x.machine == doc.machine && x.id == doc.name)
        {
            d.new = false;
        }
        if !self.reads.contains(doc) {
            self.reads.push(doc.clone());
        }
    }
    /// The document a reader program shows.
    fn doc_of(&self, viewer: &Agent) -> Option<&DocRow> {
        self.docs
            .iter()
            .find(|d| d.machine == viewer.machine && crate::docs::viewer_name(&d.id) == viewer.name)
    }
    /// The document shown in a cell, drawn by the app or by a reader program.
    fn doc_shown_in(&self, cell: u32) -> Option<&DocRow> {
        if self
            .panes
            .get(&cell)
            .and_then(|p| p.doc.as_ref())
            .is_some_and(|d| d.browsing())
        {
            return None;
        }
        self.doc_row_in(cell)
            .or_else(|| self.card_row(cell))
            .or_else(|| {
                self.agent_in(cell)
                    .filter(|a| a.viewer)
                    .and_then(|a| self.doc_of(a))
            })
    }
    /// List a reader program at once, even if the next refresh does not have it yet.
    fn add_viewer(&mut self, d: &DocRow) -> Id {
        let viewer = Id::new(&d.machine, &crate::docs::viewer_name(&d.id));
        if !self.agents.iter().any(|a| a.id() == viewer) {
            let a = Agent {
                machine: viewer.machine.clone(),
                name: viewer.name.clone(),
                agent_id: String::new(),
                project: d.project.clone(),
                status: "starting".into(),
                harness: String::new(),
                pane: None,
                run: None,
                queued: 0,
                viewer: true,
                main: Some(false),
                main_target: None,
                cwd: String::new(),
                update: None,
                stale: false,
                typing: false,
                mixed: false,
                stalled: false,
                over_budget: false,
                quiet: 0,
            };
            self.fresh.insert(a.id(), (a.clone(), Instant::now()));
            self.agents.push(a);
        }
        viewer
    }
    /// A file the app cannot draw (PDF, Office): its reader program runs; it shows in a cell the
    /// person goes to.
    fn doc_opened_legacy(&mut self, d: &DocRow) {
        let project = Id::new(&d.machine, &d.project);
        self.collapsed.remove(&project);
        self.set_project(Some(project.clone()));
        let viewer = self.add_viewer(d);
        let cell = match self.cell_of(&viewer) {
            Some((_, _, cell)) => cell,
            None => {
                let cell = self.cell_for_person(&project);
                if !self.fill_viewer(cell, viewer) {
                    return;
                }
                cell
            }
        };
        self.goto_cell(cell);
        self.mark_read(&Id::new(&d.machine, &d.id));
        self.sel = None;
        self.recapture();
        self.poke_machine(&d.machine);
    }
    fn fill_viewer(&mut self, cell: u32, viewer: Id) -> bool {
        if !self.doc_can_replace(cell) {
            return false;
        }
        self.stash_doc_pane(cell);
        let pane = self.panes.entry(cell).or_default();
        let old = pane.agent.replace(viewer);
        pane.doc = None;
        pane.view.next = None;
        self.release(old);
        self.stamp(cell);
        true
    }
    /// The reader program of a document an agent asked for beside itself.
    fn beside_opened_legacy(&mut self, d: &DocRow) {
        let viewer = self.add_viewer(d);
        if self.cell_of(&viewer).is_some() {
            return;
        }
        let by = d.by.as_ref().map(|b| Id::new(&d.machine, b));
        match by
            .as_ref()
            .and_then(|b| self.cell_for_doc_beside(b, &d.title))
        {
            Some(cell) => {
                if !self.fill_viewer(cell, viewer) {
                    return;
                }
                if let Some(by) = by {
                    self.beside.insert(by, cell);
                }
                self.recapture();
            }
            None => {
                self.ending.push(viewer);
                self.add_doc_tab(d);
            }
        }
    }
    /// The reader program of a document an agent asked for as a tab.
    fn doc_tab_opened_legacy(&mut self, d: &DocRow) {
        let viewer = self.add_viewer(d);
        if self.cell_of(&viewer).is_some() {
            return;
        }
        let project = Id::new(&d.machine, &d.project);
        let cell = self.cell_in_new_tab(&project, &tab_label(&d.title));
        if !self.fill_viewer(cell, viewer) {
            return;
        }
        self.recapture();
        self.poke_machine(&d.machine);
    }
    /// An agent asked for documents to open (`pctl show --open`). Beside: the document comes
    /// next to the agent's cell, wherever that tab is (see `cell_beside`); else, and for a tab,
    /// a tab of its own. No focus moves, and it stays unread.
    fn open_asked(&mut self, core: &Core) -> bool {
        let asked = std::mem::take(&mut self.asked);
        for d in &asked {
            // The key is the document's id alone: the computer part that older apps added is a
            // viewer's own label, which differs from one app to the next.
            let (project, key) = (Id::new(&d.machine, &d.project), d.id.clone());
            // The computer that holds the project opens what every app draws itself.
            if d.owner_opens() && self.owner_places(&project) {
                continue;
            }
            let older = format!("/{}", d.id);
            if self.tabs.get(&project).is_some_and(|t| {
                t.opens
                    .iter()
                    .any(|(k, n)| (*k == key || k.ends_with(&older)) && *n >= d.open_seq)
            }) {
                continue;
            }
            if let Some(t) = self.tabs.get_mut(&project) {
                t.opens.insert(key, d.open_seq);
            }
            let beside = self.can_open_beside(d);
            if d.card() {
                self.card_asked(d, beside);
            } else if !d.native {
                let req = json!({"action": "doc_open", "doc": d.id, "read": false});
                let who = d.by.as_deref().unwrap_or("An agent");
                let (ok, then) = if beside {
                    (format!("{who} opened {}", d.title), Then::Beside(d.clone()))
                } else {
                    (
                        format!("{who} put {} in a tab", d.title),
                        Then::DocTab(d.clone()),
                    )
                };
                self.act_on(core, &d.machine.clone(), req, ok, then);
            } else if beside {
                self.beside_opened(d);
            } else {
                self.add_doc_tab(d);
            }
        }
        !asked.is_empty()
    }
    /// Workers that agents asked to have beside them or away (`pctl place`).
    fn place_asked(&mut self) -> bool {
        let asked = std::mem::take(&mut self.placing);
        for (machine, r) in &asked {
            let way = if r.way == "away" {
                Way::Away
            } else {
                Way::Beside
            };
            // Of several apps showing the project, the first to act records it in the shared layout;
            // a computer that arranges its projects itself acts on it there.
            let project = Id::new(machine, &r.project);
            if self.owner_places(&project) {
                continue;
            }
            if self
                .tabs
                .get(&project)
                .is_some_and(|t| t.applied_places >= r.seq)
            {
                continue;
            }
            if let Some(t) = self.tabs.get_mut(&project) {
                t.applied_places = r.seq;
            }
            let (me, who) = (Id::new(machine, &r.by), Id::new(machine, &r.who));
            match self.place_worker(&me, &who, way) {
                Ok(line) => self.say(line),
                // Short, as the owner's: about 40 columns beside the label.
                Err(why) => self.say(format!("{} not moved: {why}", r.who)),
            }
        }
        !asked.is_empty()
    }
    /// Whether a document asked for "beside" can come next to the agent: the agent is of the
    /// document's project and has a cell.
    fn can_open_beside(&self, d: &DocRow) -> bool {
        d.open.as_deref() == Some("beside")
            && d.by.as_ref().is_some_and(|b| {
                let by = Id::new(&d.machine, b);
                self.agents
                    .iter()
                    .any(|a| a.id() == by && a.project == d.project)
                    && self.cell_of(&by).is_some()
            })
    }
    /// A page or picture an agent asked for: a card next to the agent, or in a tab of its own.
    fn card_asked(&mut self, d: &DocRow, beside: bool) {
        let doc = Id::new(&d.machine, &d.id);
        if self.card_cell_of(&doc).is_some() {
            return;
        }
        let project = Id::new(&d.machine, &d.project);
        let by = d.by.as_ref().map(|b| Id::new(&d.machine, b));
        let cell = by
            .as_ref()
            .filter(|_| beside)
            .and_then(|b| self.cell_for_doc_beside(b, &d.title))
            .unwrap_or_else(|| self.cell_in_new_tab(&project, &tab_label(&d.title)));
        if !self.put_card(cell, &doc) {
            return;
        }
        if let (true, Some(by)) = (beside, by) {
            self.beside.insert(by, cell);
        }
        self.say(format!(
            "{} showed {}",
            d.by.as_deref().unwrap_or("An agent"),
            d.title
        ));
    }
    /// The cell that holds the card of this document, in any tab.
    fn card_cell_of(&self, doc: &Id) -> Option<u32> {
        self.tabs.values().flat_map(|t| t.cells()).find(|c| {
            self.panes
                .get(c)
                .and_then(|p| p.card.as_ref())
                .is_some_and(|d| d == doc)
        })
    }
    /// A document an agent asked for becomes a tab of its project, after the others.
    fn add_doc_tab(&mut self, d: &DocRow) {
        let id = Id::new(&d.machine, &d.id);
        if self.doc_cell_of(&id).is_some() || !d.native {
            return;
        }
        let project = Id::new(&d.machine, &d.project);
        let cell = self.cell_in_new_tab(&project, &tab_label(&d.title));
        if !self.put_doc(cell, d) {
            return;
        }
        self.say(format!(
            "{} put {} in the tabs of {}",
            d.by.as_deref().unwrap_or("An agent"),
            d.title,
            d.project
        ));
    }
    /// The cell opened beside this agent for its documents, while it still shows one in the
    /// agent's tab and the person is not in it.
    fn beside_cell(&self, agent: &Id) -> Option<u32> {
        let cell = *self.beside.get(agent)?;
        let (p, t, _) = self.cell_of(agent)?;
        let tab = self.tabs.get(&p)?.list.get(t)?;
        let shows_doc = tab.tree.leaves().iter().any(|c| **c == cell)
            && (self.is_doc_cell(cell)
                || self.is_card_cell(cell)
                || self.agent_in(cell).is_some_and(|a| a.viewer));
        let used = self.project.as_ref() == Some(&p) && self.focused() == cell;
        (shows_doc && !used && !tab.pinned).then_some(cell)
    }
    /// The cell for a document asked for beside `agent`: the cell of its earlier document, else
    /// a new one next to it.
    fn cell_for_doc_beside(&mut self, agent: &Id, title: &str) -> Option<u32> {
        match self.beside_cell(agent) {
            Some(cell) => Some(cell),
            None => self.cell_beside(agent, &tab_label(title)),
        }
    }
    /// The document asked for beside an agent takes the cell that agent's earlier document has,
    /// else a new cell next to the agent's own.
    fn beside_opened(&mut self, d: &DocRow) {
        let doc = Id::new(&d.machine, &d.id);
        if self.doc_cell_of(&doc).is_some() {
            return;
        }
        let by = d.by.as_ref().map(|b| Id::new(&d.machine, b));
        let cell = by
            .as_ref()
            .and_then(|b| self.cell_for_doc_beside(b, &d.title));
        let (Some(by), Some(cell)) = (by, cell) else {
            return self.add_doc_tab(d);
        };
        if !self.put_doc(cell, d) {
            return;
        }
        self.beside.insert(by, cell);
        self.say(format!(
            "{} opened {}",
            d.by.as_deref().unwrap_or("An agent"),
            d.title
        ));
    }
    /// The person focused a cell with a document that is still new: it is read.
    fn note_read(&mut self, cell: u32) {
        let Some(d) = self.doc_shown_in(cell).filter(|d| d.new) else {
            return;
        };
        let id = Id::new(&d.machine, &d.id);
        if !self.reads.contains(&id) {
            self.reads.push(id);
        }
    }
    /// Tell the computers which documents the person has now looked at.
    fn read_docs(&mut self, core: &Core) -> bool {
        let reads = std::mem::take(&mut self.reads);
        for id in &reads {
            for doc in self
                .docs
                .iter_mut()
                .filter(|x| x.machine == id.machine && x.id == id.name)
            {
                doc.new = false;
            }
            let req = json!({"action": "doc_read", "doc": id.name});
            if id.machine.is_empty() {
                let _ = bridge::act_as(core, &self.actor, &req);
            } else {
                // The answer is not waited for: the next list says whether it was read.
                let mut op = req;
                op["op"] = json!("act");
                let _ = self.request(&id.machine, op, None);
            }
        }
        !reads.is_empty()
    }
    /// An agent just added: listed at once, even if the next refresh does not have it yet.
    fn listed(&mut self, project: &Id, name: &str) -> Agent {
        if let Some(a) = self
            .agents
            .iter()
            .find(|a| a.machine == project.machine && a.project == project.name && a.name == name)
        {
            return a.clone();
        }
        let a = Agent {
            machine: project.machine.clone(),
            name: name.into(),
            agent_id: String::new(),
            project: project.name.clone(),
            status: "starting".into(),
            harness: String::new(),
            stale: false,
            pane: None,
            run: None,
            queued: 0,
            typing: false,
            mixed: false,
            stalled: false,
            over_budget: false,
            quiet: 0,
            viewer: false,
            main: None,
            main_target: None,
            cwd: String::new(),
            update: None,
        };
        self.agents.push(a.clone());
        self.fresh.insert(a.id(), (a.clone(), Instant::now()));
        a
    }
    /// A shell just started: it takes the cell made for it, else a place by role. A list that
    /// came in first (another computer) may have placed it already: then the empty cell goes.
    fn terminal_opened(&mut self, project: &Id, name: &str, cell: Option<u32>) {
        let a = self.listed(project, name);
        let empty = cell.filter(|c| self.empty_cell(*c) && self.cell_home(*c).is_some());
        match (self.cell_in(project, &a.id()), empty) {
            (Some((_, there)), made) => {
                if let Some(cell) = made
                    && self
                        .tabs
                        .get_mut(project)
                        .is_some_and(|t| t.remove_cell(cell))
                {
                    self.drop_cell(cell);
                    self.laid_out();
                }
                self.goto_cell(there);
            }
            (None, Some(cell)) => {
                if let Some(t) = self.tabs.get_mut(project) {
                    t.placed.insert(name.to_string());
                }
                let pane = self.panes.entry(cell).or_default();
                pane.agent = Some(a.id());
                pane.view.next = None;
                self.goto_cell(cell);
            }
            (None, None) => {
                self.place_new(project);
                self.open_agent(&a.id());
            }
        }
        self.recapture();
        self.save_soon();
        self.poke_machine(&project.machine);
    }
    /// A new project: on this computer when it runs a server, or on a computer shown here whose
    /// pctl takes `project_add`; with several, a menu asks which (the one on screen first).
    fn project_hosts(&self) -> Vec<(String, String)> {
        let mut on: Vec<(String, String)> = vec![];
        if !self.multi() || self.local_connected() {
            on.push((String::new(), self.label("")));
        }
        for m in self
            .machines
            .iter()
            .filter(|m| !m.is_local() && m.unusable().is_none() && m.can("project_add"))
        {
            on.push((m.id.clone(), m.label.clone()));
        }
        on
    }
    fn project_form(&mut self) {
        let mut on = self.project_hosts();
        match on.len() {
            0 => self.say("No computer here can hold a new project: this one runs no pctl server, and the others are away or run an older pctl"),
            1 => self.new_project_on(on.remove(0).0),
            _ => {
                let here = self.project.as_ref().map_or("", |p| p.machine.as_str());
                let sel = on.iter().position(|(m, _)| m == here).unwrap_or(0);
                self.modal = Some(Modal::Menu {
                    title: "New project on".into(),
                    items: on
                        .into_iter()
                        .map(|(m, label)| (label, Act::NewProjectOn(m)))
                        .collect(),
                    x: 1,
                    y: 1,
                    sel,
                });
            }
        }
    }
    fn new_project_on(&mut self, on: String) {
        self.modal = Some(Modal::Form(Box::new(Form {
            request: crate::id(),
            root: None,
            fields: vec![
                Field {
                    label: "Name",
                    value: String::new(),
                    at: line::END,
                    choices: &[],
                    hint: "the folder's name, or another",
                },
                Field {
                    label: "Folder",
                    value: String::new(),
                    at: line::END,
                    choices: &[],
                    hint: "the project's folder (absolute path)",
                },
            ],
            focus: 0,
            error: String::new(),
            existing: None,
            busy: false,
            rename: None,
            on,
        })));
    }
    fn modal_key(&mut self, core: &Core, k: KeyEvent) {
        self.flush_typed(core);
        match &mut self.modal {
            Some(Modal::WebQr(Err(_))) => {
                if k.code == KeyCode::Esc {
                    self.modal = None;
                }
            }
            Some(Modal::Help | Modal::WebQr(Ok(_))) => self.modal = None,
            Some(Modal::Rename {
                text, at, fresh, ..
            }) => match k.code {
                KeyCode::Esc => self.modal = None,
                KeyCode::Enter => self.apply_rename(),
                _ => {
                    // The old name is offered whole: the first edit replaces it, a move keeps it.
                    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
                    let edit = matches!(k.code, KeyCode::Backspace | KeyCode::Delete)
                        || matches!(k.code, KeyCode::Char(_)) && !ctrl;
                    if std::mem::take(fresh) && edit {
                        text.clear();
                    }
                    line::key(text, at, k);
                }
            },
            Some(Modal::Confirm { scroll, .. }) => match k.code {
                KeyCode::Down => *scroll = scroll.saturating_add(1),
                KeyCode::Up => *scroll = scroll.saturating_sub(1),
                KeyCode::Enter | KeyCode::Char('y') => {
                    if let Some(Modal::Confirm { act, .. }) = self.modal.take() {
                        self.run_act(core, act);
                    }
                }
                KeyCode::Esc | KeyCode::Char('n') => self.modal = None,
                _ => {}
            },
            Some(Modal::Menu { items, sel, .. }) => match k.code {
                KeyCode::Up => *sel = sel.saturating_sub(1),
                KeyCode::Down => *sel = (*sel + 1).min(items.len().saturating_sub(1)),
                KeyCode::Enter => {
                    let i = *sel;
                    self.menu_pick(core, i);
                }
                KeyCode::Char(' ') => {
                    if let Some(mark) = items.get(*sel).and_then(|(_, act)| Self::menu_mark(act)) {
                        self.menu_do(core, mark);
                    }
                }
                KeyCode::Right => {
                    let i = *sel;
                    if self
                        .modal
                        .as_ref()
                        .and_then(|m| match m {
                            Modal::Menu { items, .. } => items.get(i),
                            _ => None,
                        })
                        .is_some_and(|(_, act)| self.menu_opens(act))
                    {
                        self.menu_pick(core, i);
                    }
                }
                KeyCode::Left => self.menu_back(),
                KeyCode::Esc if !self.menu_parents.is_empty() => self.menu_back(),
                // Out of a new project's folder list: back to its form.
                KeyCode::Esc if self.folder_form.is_some() => self.folder_back(None, None),
                KeyCode::Esc => self.modal = None,
                _ => {}
            },
            Some(Modal::Form(f)) => {
                let n = f.fields.len();
                let field = &mut f.fields[f.focus];
                match k.code {
                    KeyCode::Esc => self.modal = None,
                    KeyCode::Enter if f.busy => {}
                    KeyCode::Enter => self.submit(core),
                    KeyCode::Tab | KeyCode::Down => f.focus = (f.focus + 1) % n,
                    KeyCode::BackTab | KeyCode::Up => f.focus = (f.focus + n - 1) % n,
                    KeyCode::Left | KeyCode::Right if !field.choices.is_empty() => {
                        let c = field.choices;
                        let i = c.iter().position(|v| *v == field.value).unwrap_or(0);
                        let j = if k.code == KeyCode::Right {
                            (i + 1) % c.len()
                        } else {
                            (i + c.len() - 1) % c.len()
                        };
                        field.value = c[j].to_string();
                    }
                    _ if field.choices.is_empty() => {
                        line::key(&mut field.value, &mut field.at, k);
                    }
                    _ => {}
                }
            }
            None => {}
        }
    }
    fn submit(&mut self, core: &Core) {
        let Some(Modal::Form(f)) = &mut self.modal else {
            return;
        };
        if f.busy {
            return;
        }
        if let Some(asked) = f.rename.clone() {
            let name = f.fields[0].value.trim().to_string();
            if !plain_name(&name) {
                f.error =
                    "Use letters, digits, '-', '_' or '.' in the name (it is also a msg address)."
                        .into();
                return;
            }
            self.modal = None;
            return match asked {
                Act::RenameSession(a, _) if a.name != name => {
                    self.modal = Some(Modal::Confirm {
                        scroll: 0,
                        text: format!(
                            "Rename {} to {name}? Its msg address becomes {name}. Its cells, run and conversation stay.",
                            a.name
                        ),
                        button: "Rename",
                        act: Act::RenameSession(a, Some(name)),
                    })
                }
                Act::RenameProject(p, _) if p.name != name => {
                    self.run_act(core, Act::RenameProject(p, Some(name)))
                }
                _ => {}
            };
        }
        if let Some(p) = f.root.clone() {
            let folder = f.fields[0].value.trim().to_string();
            let req = json!({"action":"project_root", "project":p.name, "folder":folder});
            if p.machine.is_empty() {
                match bridge::act_as(core, &self.actor, &req) {
                    Ok(_) => {
                        self.modal = None;
                        self.say("Root reconnected; session working directories and conversations unchanged");
                        self.poke();
                    }
                    Err(e) => f.error = format!("{e:#}"),
                }
            } else {
                f.busy = true;
                let request = f.request.clone();
                if let Some(rx) = self.request(
                    &p.machine,
                    json!({"op":"act", "action":"project_root", "project":p.name, "folder":folder}),
                    Some(ACT_WITHIN),
                ) {
                    self.tasks.push((rx, Task::ProjectRoot(p, request)));
                } else if let Some(Modal::Form(f)) = &mut self.modal {
                    f.busy = false;
                }
            }
            return;
        }
        let v = |i: usize| f.fields[i].value.trim().to_string();
        let mut new_root = String::new();
        let result: Result<String> = {
            {
                let (mut name, folder) = (v(0), v(1));
                if folder.is_empty() {
                    f.error = "A folder is needed.".into();
                    return;
                }
                if name.is_empty() {
                    name = std::path::Path::new(&folder)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                }
                if !plain_name(&name) {
                    f.error = "Use letters, digits, '-', '_' or '.' in the name (it is also a msg address).".into();
                    return;
                }
                let root = std::fs::canonicalize(&folder).map(|r| r.to_string_lossy().into_owned());
                let open = f.on.is_empty()
                    && self.machines[0]
                        .projects
                        .iter()
                        .any(|(n, r)| *n == name && root.as_deref().is_ok_and(|c| c == r));
                if open {
                    let id = Id::new("", &name);
                    if f.existing.as_ref() == Some(&id) {
                        self.modal = None;
                        self.collapsed.remove(&id);
                        self.set_project(Some(id));
                    } else {
                        f.error = format!("{name} is already open here. Press Enter to show it.");
                        f.existing = Some(id);
                    }
                    return;
                }
                let req = json!({"action": "project_add", "name": name, "folder": folder});
                if !f.on.is_empty() {
                    // The folder is a path on that computer: it checks it.
                    f.busy = true;
                    f.error = String::new();
                    let on = f.on.clone();
                    let ok = format!("Added project {name} on {}", self.label(&on));
                    let p = Id::new(&on, &name);
                    return self.act_on(core, &on, req, ok, Then::ProjectAdded(p));
                }
                bridge::act_as(core, &self.actor, &req)
                    .map(|pr| {
                        new_root = pr["root"].as_str().unwrap_or_default().to_string();
                    })
                    .map(|_| name)
            }
        };
        match result {
            Ok(name) => {
                self.modal = None;
                self.set_project(Some(Id::new("", &name)));
                self.machines[0].projects.push((name.clone(), new_root));
                self.say(format!("Added project {name}."));
                self.poke();
            }
            Err(e) => {
                if let Some(Modal::Form(f)) = &mut self.modal {
                    f.error = format!("{e:#}");
                }
            }
        }
    }

    // ---- drawing ----

    /// The mark of an agent: what its status says, or "?" while its computer is away (the status
    /// shown would be the last one heard, which nobody can vouch for).
    fn agent_glyph(&self, a: &Agent) -> (&'static str, Style) {
        let away = self
            .mach(&a.machine)
            .is_some_and(|m| m.unusable().is_some());
        self.glyph(if away { "away" } else { &a.status })
    }
    fn glyph(&self, status: &str) -> (&'static str, Style) {
        let p = self.pal;
        match status {
            "blocked" => (
                "!",
                Style::default().fg(p.danger).add_modifier(Modifier::BOLD),
            ),
            "working" | "updating" => ("●", Style::default().fg(p.cyan)),
            "idle" => ("●", Style::default().fg(p.accent)),
            "exited" => ("×", Style::default().fg(p.muted)),
            "stopped" => ("○", Style::default().fg(p.muted)),
            _ => ("?", Style::default().fg(p.muted)),
        }
    }
    fn hit(&mut self, r: Rect, h: Hit) {
        self.hits.push((r, h));
    }

    fn render(&mut self, f: &mut Frame) {
        if self.modal.is_some() {
            self.cancel_dock();
        }
        self.hits.clear();
        self.page_at.clear();
        let p = self.pal;
        let area = f.area();
        f.render_widget(Block::default().style(p.base()), area);
        if area.height < 4 || area.width < 30 {
            f.render_widget(Paragraph::new("Window too small for pctl"), area);
            return;
        }
        let main = Rect {
            height: area.height - 1,
            ..area
        };
        let side_w = if self.sidebar {
            self.sidebar_w.min(main.width / 2)
        } else {
            0
        };
        let right_x = if self.sidebar {
            main.x + side_w + 1
        } else {
            main.x
        };
        let right = Rect {
            x: right_x,
            width: main.width - (right_x - main.x),
            ..main
        };
        if self.sidebar {
            self.render_sidebar(
                f,
                Rect {
                    width: side_w,
                    ..main
                },
            );
            let edge = Rect {
                x: main.x + side_w,
                width: 1,
                ..main
            };
            let line: Vec<Line> = (0..edge.height).map(|_| Line::from("│")).collect();
            f.render_widget(
                Paragraph::new(line).style(Style::default().fg(p.border).bg(p.bg)),
                edge,
            );
            self.hit(edge, Hit::SidebarEdge);
        }
        self.render_tabs(f, Rect { height: 1, ..right });
        let term = Rect {
            y: right.y + 1,
            height: right.height.saturating_sub(1),
            ..right
        };
        self.term = term;
        self.place();
        self.render_term(f, term);
        self.render_status(
            f,
            Rect {
                y: area.y + area.height - 1,
                height: 1,
                ..area
            },
        );
        self.render_dock(f);
        self.render_modal(f, area);
    }

    fn render_sidebar(&mut self, f: &mut Frame, r: Rect) {
        let p = self.pal;
        f.render_widget(Block::default().style(p.body()), r);
        self.side_area = r;
        let mut y = r.y;
        let line = |f: &mut Frame, y: u16, spans: Vec<Span<'static>>, style: Style| {
            f.render_widget(
                Paragraph::new(Line::from(spans)).style(style),
                Rect {
                    x: r.x,
                    y,
                    width: r.width,
                    height: 1,
                },
            );
        };
        line(
            f,
            y,
            vec![Span::styled(
                " PROJECTS",
                Style::default().fg(p.muted).add_modifier(Modifier::BOLD),
            )],
            p.body(),
        );
        let manage = Rect {
            x: r.x + r.width.saturating_sub(8),
            y,
            width: 3,
            height: 1,
        };
        f.render_widget(
            Paragraph::new("[≡]").style(Style::default().fg(p.accent)),
            manage,
        );
        self.hit(manage, Hit::ManageProjects);
        // A new project, on this computer or one shown here that takes it (`project_form`).
        let plus = Rect {
            x: r.x + r.width.saturating_sub(4),
            y,
            width: 3,
            height: 1,
        };
        f.render_widget(
            Paragraph::new("[+]").style(Style::default().fg(p.accent)),
            plus,
        );
        self.hit(plus, Hit::NewProject);
        y += 1;
        let rows = self.side_rows();
        self.clamp_side_selection(&rows);
        if rows.is_empty() {
            if self.machines[0].loaded {
                line(
                    f,
                    y + 1,
                    vec![Span::raw(" No visible projects.")],
                    Style::default().fg(p.muted),
                );
                let b = Rect {
                    x: r.x + 1,
                    y: y + 2,
                    width: 13.min(r.width),
                    height: 1,
                };
                f.render_widget(
                    Paragraph::new("[+ Project]").style(Style::default().fg(p.accent)),
                    b,
                );
                self.hit(b, Hit::NewProject);
            }
            return;
        }
        // With machines shown, their projects sit one step in.
        let step = u16::from(self.multi());
        let pad = |n: u16| " ".repeat((n + step) as usize);
        // A row that came into focus (keyboard, or another agent on screen) is brought into view.
        let cap = (r.height as usize).saturating_sub(1);
        let current = self.current().map(Agent::id);
        let seen = (self.in_sidebar, self.side_sel, current.clone());
        let want = if self.in_sidebar && (seen.0, seen.1) != (self.side_seen.0, self.side_seen.1) {
            Some(self.side_sel)
        } else if seen.2 != self.side_seen.2 {
            current.and_then(|c| {
                rows.iter()
                    .position(|r| matches!(r, SideRow::Agent(a) if *a == c))
            })
        } else {
            None
        };
        self.side_seen = seen;
        if let Some(i) = want {
            self.side_off = reveal(rows.len(), cap, self.side_off, i);
        }
        let (off, shown, above, below) = side_window(rows.len(), cap, self.side_off);
        self.side_off = off;
        self.side_max = if rows.len() > cap && cap >= 3 {
            rows.len() - cap + 1
        } else {
            0
        };
        let more = |f: &mut Frame, this: &mut Self, y: u16, up: bool, n: usize| {
            let text = format!(" {} {n} more", if up { "▲" } else { "▼" });
            line(f, y, vec![Span::raw(text)], Style::default().fg(p.muted));
            this.hit(
                Rect {
                    x: r.x,
                    y,
                    width: r.width,
                    height: 1,
                },
                Hit::SideMore(up),
            );
        };
        if above > 0 {
            more(f, self, y, true, above);
            y += 1;
        }
        for (i, row) in rows.iter().enumerate().skip(off).take(shown) {
            let selected_row = self.in_sidebar && i == self.side_sel;
            let base = if selected_row {
                Style::default().fg(p.text).bg(p.raised)
            } else {
                p.body()
            };
            let rect = Rect {
                x: r.x,
                y,
                width: r.width,
                height: 1,
            };
            let muted = |machine: &str| self.refused(machine).is_some();
            match row {
                SideRow::MachineRule | SideRow::ProjectRule => {
                    let (glyph, color) = if matches!(row, SideRow::MachineRule) {
                        ("━", p.muted)
                    } else {
                        ("─", p.border)
                    };
                    line(
                        f,
                        y,
                        vec![Span::raw(glyph.repeat(r.width as usize))],
                        Style::default().fg(color),
                    );
                }
                SideRow::Machine(id) => {
                    let open = !self.collapsed_machines.contains(id);
                    let blocked = self
                        .agents
                        .iter()
                        .filter(|a| &a.machine == id && a.status == "blocked" && !a.viewer)
                        .count();
                    let st = if selected_row {
                        Style::default().fg(p.accent).add_modifier(Modifier::BOLD)
                    } else if muted(id) {
                        Style::default().fg(p.muted).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(p.text).add_modifier(Modifier::BOLD)
                    };
                    // Another computer running another build says which.
                    let mut label = self.label(id);
                    if let Some(v) = self.mach(id).and_then(Mach::other_version) {
                        label = format!("{label} · pctl {v}");
                    }
                    // Its load, small: the operator's free slots when known, else load per core; only
                    // when the whole name still fits beside it (the name matters more).
                    let room = r.width.saturating_sub(7) as usize;
                    let load = self
                        .mach(id)
                        .map(Mach::load_text)
                        .filter(|l| label.chars().count() + l.chars().count() <= room)
                        .unwrap_or_default();
                    let mut spans = vec![
                        Span::raw(" "),
                        Span::raw(if open { "▾ " } else { "▸ " }),
                        Span::styled(fit(&label, room.saturating_sub(load.chars().count())), st),
                    ];
                    if !load.is_empty() {
                        spans.push(Span::styled(load, Style::default().fg(p.muted)));
                    }
                    if blocked > 0 {
                        spans.push(Span::styled(
                            format!(" !{blocked}"),
                            Style::default().fg(p.danger).add_modifier(Modifier::BOLD),
                        ));
                    }
                    line(f, y, spans, base.bg(p.raised));
                    self.hit(rect, Hit::Machine(id.clone()));
                }
                SideRow::Memory(machine) => {
                    line(f, y, vec![Span::raw(format!("{}Memory", pad(1)))], base);
                    self.hit(rect, Hit::Memory(machine.clone()));
                }
                SideRow::Note(text) => {
                    let text = fit(text, r.width.saturating_sub(4 + step) as usize);
                    line(
                        f,
                        y,
                        vec![Span::raw(format!("{}{text}", pad(2)))],
                        Style::default().fg(p.muted),
                    );
                }
                SideRow::Project(id) => {
                    let open = !self.collapsed.contains(id);
                    let mine = self.project_agents(id);
                    let blocked = mine.iter().filter(|a| a.status == "blocked").count();
                    let mut spans = vec![
                        Span::raw(" "),
                        Span::raw(format!("{}{}", pad(0), if open { "▾ " } else { "▸ " })),
                    ];
                    let current = self.project.as_ref() == Some(id);
                    let st = if muted(&id.machine) {
                        Style::default().fg(p.muted)
                    } else if current {
                        Style::default().fg(p.text).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(p.text)
                    };
                    let room = r.width.saturating_sub(7 + step) as usize;
                    let name = if self
                        .mach(&id.machine)
                        .is_some_and(|m| m.gone_projects.contains(&id.name))
                    {
                        format!("{} (gone)", fit(&id.name, room.saturating_sub(7)))
                    } else {
                        fit(&id.name, room)
                    };
                    spans.push(Span::styled(name, st));
                    if blocked > 0 {
                        spans.push(Span::styled(
                            format!(" !{blocked}"),
                            Style::default().fg(p.danger).add_modifier(Modifier::BOLD),
                        ));
                    }
                    line(f, y, spans, base);
                    self.hit(rect, Hit::Project(id.clone()));
                }
                SideRow::Agent(id) => {
                    let a = self
                        .agents
                        .iter()
                        .find(|a| a.machine == id.machine && a.name == id.name)
                        .cloned();
                    let (g, gs) = match &a {
                        Some(a) => self.agent_glyph(a),
                        None => self.glyph(""),
                    };
                    let current = self.current().is_some_and(|c| c.id() == *id);
                    let st = if current && !selected_row {
                        Style::default().fg(p.ink).bg(p.accent)
                    } else if muted(&id.machine) {
                        Style::default().fg(p.muted).bg(base.bg.unwrap_or(p.bg))
                    } else {
                        base
                    };
                    let kept = a.as_ref().map_or(0, |a| a.queued);
                    let stale = a.as_ref().is_some_and(|a| a.stale);
                    // A hold that lasts with nobody typing is marked where every session shows.
                    let stuck = a.as_ref().is_some_and(|a| a.stalled);
                    let tag = if kept > 0 {
                        format!(" {}✉{kept}", if stuck { "⚠" } else { "" })
                    } else {
                        String::new()
                    };
                    let mark = format!(
                        "{}{}",
                        if stale { " ↑" } else { "" },
                        if a.as_ref().is_some_and(|a| a.main == Some(true)) {
                            " ★".to_string()
                        } else {
                            a.as_ref().map_or(String::new(), idle_mark)
                        }
                    );
                    // The context it started with was over `[context] start_budget_percent`.
                    let full = if a.as_ref().is_some_and(|a| a.over_budget) {
                        " %"
                    } else {
                        ""
                    };
                    let room = r.width.saturating_sub(6 + step) as usize;
                    let mut spans = vec![
                        Span::raw(pad(3)),
                        Span::styled(g, gs),
                        Span::raw(" "),
                        Span::raw(fit(
                            &match self.foreground.get(id) {
                                Some(h) => format!("{} · {h}", id.name),
                                None => id.name.clone(),
                            },
                            room.saturating_sub(
                                tag.chars().count() + mark.chars().count() + full.len(),
                            ),
                        )),
                        Span::raw(mark),
                        Span::styled(full, Style::default().fg(p.warn)),
                    ];
                    if kept > 0 {
                        spans.push(Span::styled(
                            tag,
                            Style::default().fg(if stuck { p.warn } else { p.accent }),
                        ));
                    }
                    line(f, y, spans, st);
                    self.hit(rect, Hit::Agent(id.clone()));
                }
                SideRow::Doc(id) => {
                    let d = self
                        .docs
                        .iter()
                        .find(|d| d.machine == id.machine && d.id == id.name);
                    let (title, new) =
                        d.map_or((String::new(), false), |d| (d.title.clone(), d.new));
                    let st = if muted(&id.machine) {
                        Style::default().fg(p.muted).bg(base.bg.unwrap_or(p.bg))
                    } else {
                        base
                    };
                    let room = r.width.saturating_sub(10 + step) as usize;
                    let mut spans = vec![
                        Span::raw(pad(3)),
                        Span::raw("≡ "),
                        Span::raw(docs::fit_cells(&title, room)),
                    ];
                    if new {
                        spans.push(Span::styled(
                            " new",
                            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
                        ));
                    }
                    line(f, y, spans, st);
                    self.hit(rect, Hit::Doc(id.clone()));
                }
                SideRow::Stopped(project, n) => {
                    let open = if self.open_stopped.contains(project) {
                        "▾"
                    } else {
                        "▸"
                    };
                    line(
                        f,
                        y,
                        vec![Span::styled(
                            format!("{}○ {n} stopped {open}", pad(3)),
                            Style::default().fg(p.muted),
                        )],
                        base,
                    );
                    self.hit(rect, Hit::Stopped(project.clone()));
                }
                SideRow::MainAt(id) => {
                    let text = format!("main: {} @ {}", id.name, self.label(&id.machine));
                    line(
                        f,
                        y,
                        vec![
                            Span::raw(pad(3)),
                            Span::raw(fit(&text, r.width.saturating_sub(6 + step) as usize)),
                        ],
                        Style::default().fg(p.muted).bg(base.bg.unwrap_or(p.bg)),
                    );
                    self.hit(rect, Hit::Agent(id.clone()));
                }
                SideRow::Remove(project) => {
                    line(
                        f,
                        y,
                        vec![Span::styled(
                            format!("{}Remove…", pad(3)),
                            Style::default().fg(p.muted),
                        )],
                        base,
                    );
                    self.hit(rect, Hit::RemoveProject(project.clone()));
                }
            }
            y += 1;
        }
        if below > 0 {
            more(f, self, y, false, below);
        }
    }

    fn render_tabs(&mut self, f: &mut Frame, r: Rect) {
        let p = self.pal;
        f.render_widget(Block::default().style(Style::default().bg(p.panel)), r);
        let Some(project) = self.project.clone() else {
            return;
        };
        // A tab's label: its name, a pin, and a mark when one of its agents waits for the person.
        let shown = self.focused();
        let labels: Vec<(String, bool, bool)> = self
            .tabs()
            .map(|tabs| {
                tabs.list
                    .iter()
                    .map(|t| {
                        let waits = t.tree.leaves().into_iter().any(|c| {
                            *c != shown
                                && self
                                    .agent_in(*c)
                                    .is_some_and(|a| a.status == "blocked" && !a.viewer)
                        });
                        let pin = if t.pinned { "▪ " } else { "" };
                        (format!(" {pin}{} ", fit(&t.name, 20)), waits, t.pinned)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let active = self.tabs().map_or(0, |t| t.active);
        // In cells: a Korean name is twice as wide as its letters.
        let width = |l: &(String, bool, bool)| {
            unicode_width::UnicodeWidthStr::width(l.0.as_str()) as u16 + 1 + u16::from(l.1) * 2
        };
        // The tab on screen is always on the bar: the bar starts late enough for it to fit.
        let room = r.width.saturating_sub(6);
        let mut first = 0;
        while first < active && labels[first..=active].iter().map(width).sum::<u16>() + 1 > room {
            first += 1;
        }
        let mut x = r.x;
        for (i, l) in labels.iter().enumerate().skip(first) {
            let w = width(l);
            if x + w + 3 > r.x + r.width {
                break;
            }
            let on = i == active;
            let bg = if on { p.raised } else { p.panel };
            let st = if on {
                Style::default()
                    .fg(p.text)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(p.muted).bg(bg)
            };
            let rect = Rect {
                x,
                y: r.y,
                width: w,
                height: 1,
            };
            let mut spans = vec![Span::styled(l.0.clone(), st)];
            if l.1 {
                let (g, gs) = self.glyph("blocked");
                spans.push(Span::styled(format!("{g} "), gs.bg(bg)));
            }
            f.render_widget(Paragraph::new(Line::from(spans)).style(st), rect);
            self.hit(rect, Hit::Tab(i));
            x += w + 1;
        }
        let plus = Rect {
            x,
            y: r.y,
            width: 3,
            height: 1,
        };
        f.render_widget(
            Paragraph::new(" + ").style(Style::default().fg(p.accent).bg(p.panel)),
            plus,
        );
        self.hit(plus, Hit::NewTab(project));
    }

    /// Text in the middle of an area, a third of the way down. The row below it.
    fn center(&self, f: &mut Frame, r: Rect, lines: Vec<Line<'static>>) -> u16 {
        let h = lines.len() as u16;
        let y = r.y + r.height.saturating_sub(h) / 3;
        f.render_widget(
            Paragraph::new(lines)
                .alignment(ratatui::layout::Alignment::Center)
                .style(self.pal.base()),
            Rect {
                y,
                height: h.min(r.height),
                ..r
            },
        );
        y + h
    }
    fn button(&mut self, f: &mut Frame, r: Rect, y: u16, text: &str, hit: Hit) {
        let p = self.pal;
        let w = text.chars().count() as u16;
        let b = Rect {
            x: r.x + r.width.saturating_sub(w) / 2,
            y,
            width: w.min(r.width),
            height: 1,
        };
        f.render_widget(
            Paragraph::new(text.to_string()).style(Style::default().fg(p.ink).bg(p.accent)),
            b,
        );
        self.hit(b, hit);
    }

    fn render_term(&mut self, f: &mut Frame, r: Rect) {
        if !self.machines[0].loaded {
            self.center(f, r, vec![Line::from(quips::loading(self.keys.wit))]);
            return;
        }
        let Some(project) = self.project.clone() else {
            if self.multi() {
                // Machines are saved, so this is not a first run: say where each stands.
                let mut lines = vec![Line::from("Nothing to show yet."), Line::from("")];
                for m in &self.machines {
                    lines.push(Line::from(match m.unusable() {
                        Some(why) if !m.is_local() => format!("{}: {why}", m.label),
                        _ if !m.connected => format!("{}: no pctl server", m.label),
                        _ => format!("{}: no projects", m.label),
                    }));
                }
                lines.push(Line::from(""));
                let y = self.center(f, r, lines);
                if self.local_connected() {
                    self.button(f, r, y, " + Project ", Hit::NewProject);
                }
                return;
            }
            let [hello, line] = quips::welcome(self.keys.wit);
            let mut lines = vec![
                Line::from(Span::styled(
                    hello,
                    Style::default().add_modifier(Modifier::BOLD),
                )),
                Line::from(line),
                Line::from(""),
            ];
            if !self.local_connected() {
                lines.push(Line::from("No PCTL server is running yet."));
                lines.push(Line::from("Add a project with + Project; that starts one."));
            }
            lines.push(Line::from(""));
            let y = self.center(f, r, lines);
            self.button(f, r, y, " + Project ", Hit::NewProject);
            return;
        };
        let titled = self.tree().titled();
        let leaves: Vec<u32> = self.tree().leaves().into_iter().copied().collect();
        let focus = self.focused();
        if titled {
            for d in self.tree().geometry(self.term).dividers {
                self.hit(d.rect, Hit::Divider(d));
            }
        }
        for i in self.tree().shown() {
            let Some(&id) = leaves.get(i) else {
                continue;
            };
            let Some((outer, inner)) = self.panes.get(&id).map(|p| (p.outer, p.inner)) else {
                continue;
            };
            if inner.width == 0 || inner.height == 0 {
                continue;
            }
            self.hit(
                Rect {
                    width: inner.width + u16::from(inner.right() < outer.right()),
                    ..inner
                },
                Hit::Pane(id),
            );
            if titled {
                let title = Rect { height: 1, ..outer };
                self.hit(title, Hit::Title(id));
                self.render_title(f, id, title, id == focus);
                if title.width >= CLOSE_W * 3 {
                    let x = Rect {
                        x: title.x + title.width - CLOSE_W,
                        width: CLOSE_W,
                        ..title
                    };
                    self.hit(x, Hit::CloseCell(id));
                }
                if title.width >= (CLOSE_W + MENU_W) * 3 {
                    let m = Rect {
                        x: title.x + title.width - CLOSE_W - MENU_W,
                        width: MENU_W,
                        ..title
                    };
                    self.hit(m, Hit::CellMenu(id));
                }
            }
            self.render_pane(f, id, inner, &project, !titled);
            self.render_rail(f, id);
        }
        if titled {
            let p = self.pal;
            let g = self.tree().geometry(self.term);
            for d in &g.dividers {
                let line: Vec<Line> = (d.rect.y..d.rect.y + d.rect.height)
                    .map(|y| {
                        (d.rect.x..d.rect.x + d.rect.width)
                            .filter_map(|x| g.line_char(x, y))
                            .collect::<String>()
                            .into()
                    })
                    .collect();
                f.render_widget(
                    Paragraph::new(line).style(Style::default().fg(p.border).bg(p.bg)),
                    d.rect,
                );
                // A row line that starts at the cells' left edge meets the sidebar border there.
                if self.sidebar && d.dir == Dir::Down && d.rect.x == self.term.x && d.rect.x > 0 {
                    let join = Rect::new(d.rect.x - 1, d.rect.y, 1, 1);
                    f.render_widget(
                        Paragraph::new("├").style(Style::default().fg(p.border).bg(p.bg)),
                        join,
                    );
                }
            }
        }
    }

    /// A cell's title row: the computer (when machines are saved), the agent and its state.
    fn render_title(&self, f: &mut Frame, id: u32, r: Rect, focused: bool) {
        let p = self.pal;
        let a = self.agent_in(id);
        let doc = self.panes.get(&id).and_then(|p| p.doc.as_ref());
        let (text, glyph) = match a {
            Some(a) if a.viewer => {
                let title = self.doc_of(a).map_or(a.name.as_str(), |d| d.title.as_str());
                let done = if a.status == "exited" {
                    " · closed"
                } else {
                    ""
                };
                (
                    format!(" ≡ {title} · in a reader program{done} "),
                    Some(self.agent_glyph(a)),
                )
            }
            _ if self.is_card_cell(id) => {
                let t = self.card_row(id).map_or("item", |d| d.title.as_str());
                (format!(" ◧ {t} "), None)
            }
            _ if doc.is_some() => {
                // A file picked in the folder list: the title is its name, not the first document's.
                let title = self
                    .doc_row_in(id)
                    .filter(|_| doc.is_some_and(|d| !d.browsing()))
                    .map_or_else(
                        || doc.map_or("", |d| d.title.as_str()),
                        |d| d.title.as_str(),
                    );
                let from = doc
                    .filter(|d| !d.doc.machine.is_empty())
                    .map(|d| format!("{} · ", self.label(&d.doc.machine)))
                    .unwrap_or_default();
                (format!(" ≡ {from}{title} "), None)
            }
            Some(a) => {
                let name = if a.stalled {
                    let mixed = if a.mixed { " · mixed draft" } else { "" };
                    format!(" ⚠ message held >2 min{mixed} · check input · {} ", a.name)
                } else if a.mixed {
                    format!(" ⚠ message got into draft · {} ", a.name)
                } else if self.multi() {
                    format!(" {} · {} ", self.label(&a.machine), a.name)
                } else {
                    format!(" {} ", a.name)
                };
                (name, Some(self.agent_glyph(a)))
            }
            None => (" no agent ".to_string(), None),
        };
        let muted = a.is_some_and(|a| self.refused(&a.machine).is_some());
        let base = if focused {
            Style::default()
                .fg(p.ink)
                .bg(p.accent)
                .add_modifier(Modifier::BOLD)
        } else if muted {
            Style::default()
                .fg(p.muted)
                .bg(p.panel)
                .add_modifier(Modifier::DIM)
        } else {
            Style::default().fg(p.muted).bg(p.panel)
        };
        let wide = r.width >= (CLOSE_W + MENU_W) * 3;
        let room =
            r.width
                .saturating_sub(2 + CLOSE_W + if wide { MENU_W } else { 0 }) as usize;
        let mut spans = vec![Span::styled(fit(&text, room), base)];
        if let Some((g, gs)) = glyph {
            spans.push(Span::styled(g, if focused { base } else { gs.bg(p.panel) }));
        }
        f.render_widget(Block::default().style(base), r);
        f.render_widget(Paragraph::new(Line::from(spans)), r);
        if r.width >= CLOSE_W * 3 {
            let x = Rect {
                x: r.x + r.width - CLOSE_W,
                width: CLOSE_W,
                ..r
            };
            f.render_widget(Paragraph::new(" × ").style(base), x);
        }
        if wide {
            let m = Rect {
                x: r.x + r.width - CLOSE_W - MENU_W,
                width: MENU_W,
                ..r
            };
            f.render_widget(Paragraph::new(" ▾ ").style(base), m);
        }
    }

    /// What one cell holds. `lone`: it is the only thing on screen, so it also says what the
    /// project lacks (no agents yet, its computer down), as the app did before it had cells.
    fn render_pane(&mut self, f: &mut Frame, id: u32, r: Rect, project: &Id, lone: bool) {
        let p = self.pal;
        if self.is_doc_cell(id) {
            return self.render_doc(f, id, r);
        }
        if self.is_card_cell(id) {
            self.render_card(
                f,
                id,
                Rect {
                    height: r.height.saturating_sub(1),
                    ..r
                },
            );
            if r.width >= 8 && r.height > 0 {
                let control = Rect::new(r.right() - 8, r.bottom() - 1, 8, 1);
                f.render_widget(Paragraph::new("[Browse]").style(self.pal.base()), control);
                self.hit(control, Hit::BrowseDoc(id));
            }
            return;
        }
        let agent = self.agent_in(id).cloned();
        let machine = agent.as_ref().map_or(&project.machine, |a| &a.machine);
        if let Some(why) = self.refused(machine).filter(|_| agent.is_some() || lone) {
            // The last list stays in the sidebar; the screen says why there is none.
            self.center(
                f,
                r,
                vec![
                    Line::from(why),
                    Line::from(""),
                    Line::from("It is tried again on its own. Right-click the machine to try now."),
                ],
            );
            return;
        }
        let Some(a) = agent else {
            if !lone {
                self.center(f, r, vec![Line::from("Pick an agent in the sidebar")]);
                return;
            }
            let project = project.clone();
            if project.name == crate::memory::PROJECT {
                self.center(
                    f,
                    r,
                    vec![Line::from("Select Memory in the sidebar to open it again.")],
                );
                return;
            }
            let y = self.center(
                f,
                r,
                vec![
                    Line::from(format!("No agents in {} yet.", project.name)),
                    Line::from(quips::empty_project(self.keys.wit)),
                    Line::from(""),
                ],
            );
            self.button(f, r, y, " + shell ", Hit::NewShell(project));
            return;
        };
        if a.status == "starting" {
            self.center(f, r, vec![Line::from(format!("Starting {}…", a.name))]);
            return;
        }
        if let Some(line) = a.update.as_ref().filter(|_| a.status == "updating") {
            self.center(f, r, vec![Line::from(format!("Updating {line}…"))]);
            return;
        }
        // A shell the person typed `exit` in goes with its cell.
        if self.is_leaving(&a) {
            self.center(f, r, vec![Line::from(format!("Ending {}…", a.name))]);
            return;
        }
        // A run that ended (a dead pane too) shows the card at once: its last screen, then this.
        if a.ended() || !a.running() {
            let y = self.center(
                f,
                r,
                vec![
                    Line::from(format!("{} is stopped.", a.name)),
                    Line::from(""),
                ],
            );
            self.button(
                f,
                r,
                y,
                &format!(" Restart {} ", a.name),
                Hit::Start(a.id()),
            );
            self.button(f, r, y + 2, " Exit to shell ", Hit::ExitShell(a.id()));
            if y + 4 < r.y + r.height {
                self.center(
                    f,
                    Rect {
                        y: y + 4,
                        height: 1,
                        ..r
                    },
                    vec![Line::from("r restart · s shell")],
                );
            }
            return;
        }
        self.record_painted(id, r);
        let Some(view) = self.panes.get(&id).map(|p| &p.view) else {
            return;
        };
        if view.owner != (a.machine.clone(), a.pane.clone().unwrap_or_default()) {
            return;
        }
        // The theme colours the terminal too (`Palette::cell`).
        let (tbg, tfg) = (p.term_bg, p.term_fg);
        let buf = f.buffer_mut();
        for y in r.y..r.y + r.height {
            for x in r.x..r.x + r.width {
                buf[(x, y)].reset();
                buf[(x, y)].set_style(Style::default().fg(tfg).bg(tbg));
            }
        }
        // A pane taller than this area (another viewer sized it) shows its bottom rows: the input
        // line and any dialog live there, and nothing must be typed into a row out of sight.
        let reading = self.panes.get(&id).and_then(|p| p.reading.as_ref());
        let skip = reading.map_or(usize::from(self.rows_skip(id)), |r| r.top);
        let rows = reading.map_or(&view.rows, |r| r.rows.as_ref());
        for (i, row) in rows.iter().skip(skip).take(r.height as usize).enumerate() {
            let y = r.y + i as u16;
            let mut x = r.x;
            for (text, style) in row {
                if x >= r.x + r.width {
                    break;
                }
                let (fg, bg, dim) = p.cell_for(
                    text,
                    style.fg,
                    style.bg,
                    style.add_modifier.contains(Modifier::DIM),
                );
                let mut style = Style {
                    fg: Some(fg),
                    bg: Some(bg),
                    ..*style
                };
                if !dim {
                    style.add_modifier.remove(Modifier::DIM);
                }
                let width = r.x + r.width - x;
                x = if a.machine.is_empty() {
                    buf.set_stringn(x, y, text, usize::from(width), style).0
                } else {
                    term::paint_run(buf, x, y, text, width, style)
                };
            }
        }
        // The selection sits on top of the text, reversed, the way a terminal shows one. A wide
        // character is marked once, on the cell it starts at.
        if let Some((sel, a, b)) = self.sel
            && sel == id
        {
            let (a, b) = if a <= b { (a, b) } else { (b, a) };
            let drawn = rows.iter().skip(skip).take(r.height as usize);
            for (i, row) in drawn.enumerate() {
                let vrow = skip + i;
                if vrow < a.0 || vrow > b.0 {
                    continue;
                }
                let (start, end) = if vrow == a.0 && vrow == b.0 {
                    (a.1, b.1)
                } else if vrow == a.0 {
                    (a.1, usize::MAX)
                } else if vrow == b.0 {
                    (0, b.1)
                } else {
                    (0, usize::MAX)
                };
                for (_, x, w) in term::row_cells(row) {
                    if x + w > start && x <= end && x < r.width as usize {
                        let cell = &mut buf[(r.x + x as u16, r.y + i as u16)];
                        cell.set_style(cell.style().add_modifier(Modifier::REVERSED));
                    }
                }
            }
        }
        if view.size.0 > r.width || view.size.1 > r.height {
            let note = format!(
                "sized for active app ({}×{}) · any key takes it",
                view.size.0, view.size.1
            );
            f.render_widget(
                Paragraph::new(note).style(Style::default().fg(p.ink).bg(p.warn)),
                Rect { height: 1, ..r },
            );
        }
        if reading.is_none() && view.scroll > 0 {
            let note = format!(
                " ↑ {} lines back · scroll down or type to return ",
                view.scroll
            );
            let w = (note.chars().count() as u16).min(r.width);
            f.render_widget(
                Paragraph::new(note).style(Style::default().fg(p.ink).bg(p.warn)),
                Rect {
                    x: r.x + r.width - w,
                    y: r.y,
                    width: w,
                    height: 1,
                },
            );
        } else if reading.is_none()
            && let (Some((cx, cy)), true, false, None) = (
                view.cursor,
                id == self.focused(),
                self.in_sidebar,
                &self.modal,
            )
            && let Some(cy) = cy.checked_sub(skip as u16)
            && cx < r.width
            && cy < r.height
        {
            f.set_cursor_position((r.x + cx, r.y + cy));
        }
    }

    fn render_status(&mut self, f: &mut Frame, r: Rect) {
        let p = self.pal;
        let mut left = vec![Span::styled(
            " ◎ pctl ",
            Style::default()
                .fg(p.ink)
                .bg(p.accent)
                .add_modifier(Modifier::BOLD),
        )];
        if let Some(a) = self.current() {
            let (g, gs) = self.agent_glyph(a);
            let on = if self.multi() {
                format!(" {} · {} / ", self.label(&a.machine), a.project)
            } else {
                format!(" {} / ", a.project)
            };
            left.push(Span::raw(on));
            left.push(Span::styled(g, gs));
            left.push(Span::raw(format!(" {} {}", a.name, a.status)));
            if a.mixed {
                left.push(Span::styled(
                    " · message got into draft",
                    Style::default().fg(p.warn),
                ));
            }
            if a.stalled {
                left.push(Span::styled(
                    " · message held >2 min · check input",
                    Style::default().fg(p.warn),
                ));
            }
            if a.queued > 0 {
                left.push(Span::styled(
                    if a.typing {
                        format!(" · {} kept while you type", a.queued)
                    } else if a.status == "blocked" {
                        format!(" · {} kept for it", a.queued)
                    } else {
                        // Busy, not waiting for the person: nothing for them to do.
                        format!(" · {} queued until {} pauses", a.queued, a.name)
                    },
                    Style::default().fg(p.accent),
                ));
            }
        } else if let Some(d) = self.doc_shown_in(self.focused()) {
            let on = if self.multi() {
                format!(" {} · {} / ", self.label(&d.machine), d.project)
            } else {
                format!(" {} / ", d.project)
            };
            left.push(Span::raw(on));
            left.push(Span::styled("≡", Style::default().fg(p.accent)));
            left.push(Span::raw(format!(" {}", d.title)));
            if d.new {
                left.push(Span::styled(" · new", Style::default().fg(p.accent)));
            }
        }
        if self.tree().zoomed {
            left.push(Span::styled("   zoomed", Style::default().fg(p.accent)));
        }
        // While a notice is up (why it could not restart, say) it has the room.
        if self.updated && !self.notice_live() {
            left.push(Span::styled(
                if self.restart_failed {
                    "   pctl was updated · restart it by hand"
                } else {
                    "   pctl was updated · restarting when you pause"
                },
                Style::default().fg(p.warn),
            ));
        }
        // A fresh notice or the prefix hint goes first: it lasts seconds and may matter more.
        let notice: Option<Span> = if self.prefix {
            Some(Span::styled(
                format!("   {} …", self.keys.prefix.label()),
                Style::default().fg(p.warn),
            ))
        } else if self.notice_live() {
            Some(Span::styled(
                format!("   {}", self.notice),
                Style::default().fg(p.warn),
            ))
        } else {
            None
        };
        let blocked = self
            .agents
            .iter()
            .filter(|a| a.status == "blocked" && !a.viewer)
            .count();
        let quip: Option<Span> = (blocked > 0).then(|| {
            Span::styled(
                format!("   {}", quips::waiting(self.keys.wit, blocked)),
                Style::default().fg(p.danger).add_modifier(Modifier::BOLD),
            )
        });
        // On a narrow window the Theme button goes first, then Help; how to leave stays longest.
        let all = [
            (" ◐ Theme ", Hit::Theme),
            (" ? Help ", Hit::Help),
            (" ⏏ Leave ", Hit::Detach),
        ];
        let width_of = |b: &[(&str, Hit)]| -> u16 {
            b.iter().map(|(t, _)| t.chars().count() as u16 + 1).sum()
        };
        let skip = (0..=all.len())
            .find(|k| r.width > width_of(&all[*k..]) + 16)
            .unwrap_or(all.len());
        let buttons: Vec<(&str, Hit)> = all[skip..].to_vec();
        let bw = width_of(&buttons);
        let show = !buttons.is_empty();
        // The text stops before the buttons and ends with "…" instead of running under them.
        let room = if show { r.width - bw } else { r.width } as usize;
        let left = fit_status(left, notice, quip, room);
        f.render_widget(
            Paragraph::new(Line::from(left)).style(Style::default().fg(p.text).bg(p.panel)),
            Rect {
                width: room as u16,
                ..r
            },
        );
        f.render_widget(
            Block::default().style(Style::default().bg(p.panel)),
            Rect {
                x: r.x + room as u16,
                width: r.width - room as u16,
                ..r
            },
        );
        if show {
            let mut x = r.x + r.width;
            for (text, hit) in buttons.into_iter().rev() {
                let w = text.chars().count() as u16;
                x -= w;
                let b = Rect { x, width: w, ..r };
                f.render_widget(
                    Paragraph::new(text).style(Style::default().fg(p.text).bg(p.raised)),
                    b,
                );
                self.hit(b, hit);
                x -= 1;
            }
        }
    }

    fn render_menus(&mut self, f: &mut Frame, area: Rect, current: &Modal) {
        let parents = std::mem::take(&mut self.menu_parents);
        let mut frames: Vec<(&Modal, Rect)> = Vec::new();
        let mut visible = 0;
        for (level, menu) in parents.iter().chain(std::iter::once(current)).enumerate() {
            let Modal::Menu {
                title, items, x, y, ..
            } = menu
            else {
                continue;
            };
            let width = items
                .iter()
                .map(|(text, act)| {
                    unicode_width::UnicodeWidthStr::width(text.as_str())
                        + if self.menu_opens(act) { 2 } else { 0 }
                })
                .max()
                .unwrap_or(10)
                .max(unicode_width::UnicodeWidthStr::width(title.as_str()))
                .saturating_add(4)
                .min(usize::from(area.width)) as u16;
            let height = items.len().saturating_add(2).min(usize::from(area.height)) as u16;
            let (x, y) = match frames.last() {
                Some((Modal::Menu { sel, .. }, parent)) => {
                    let x = if width <= area.right().saturating_sub(parent.right()) {
                        parent.right()
                    } else if width <= parent.x.saturating_sub(area.x) {
                        parent.x - width
                    } else {
                        visible = level;
                        parent.x.min(area.right().saturating_sub(width))
                    };
                    let room = usize::from(parent.height.saturating_sub(2));
                    let start = sel.saturating_sub(room.saturating_sub(1));
                    (
                        x,
                        if visible == level {
                            parent.y
                        } else {
                            parent
                                .y
                                .saturating_add(1)
                                .saturating_add((sel - start) as u16)
                        },
                    )
                }
                _ => (*x, *y),
            };
            frames.push((
                menu,
                Rect {
                    x: x.clamp(area.x, area.right().saturating_sub(width)),
                    y: y.clamp(area.y, area.bottom().saturating_sub(height)),
                    width,
                    height,
                },
            ));
        }
        for (level, (menu, r)) in frames.iter().enumerate().skip(visible) {
            let Modal::Menu {
                title, items, sel, ..
            } = menu
            else {
                continue;
            };
            f.render_widget(Clear, *r);
            f.render_widget(
                Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" {title} "))
                    .style(Style::default().fg(self.pal.text).bg(self.pal.raised))
                    .border_style(Style::default().fg(self.pal.accent)),
                *r,
            );
            self.hit(*r, Hit::MenuFrame);
            let room = usize::from(r.height.saturating_sub(2));
            let start = sel.saturating_sub(room.saturating_sub(1));
            for (i, (text, act)) in items.iter().enumerate().skip(start).take(room) {
                let row = Rect {
                    x: r.x.saturating_add(1),
                    y: r.y.saturating_add(1).saturating_add((i - start) as u16),
                    width: r.width.saturating_sub(2),
                    height: 1,
                };
                let style = if i == *sel {
                    Style::default().fg(self.pal.ink).bg(self.pal.accent)
                } else {
                    Style::default()
                };
                f.render_widget(
                    Paragraph::new(format!(
                        " {text}{}",
                        if self.menu_opens(act) { " ›" } else { "" }
                    ))
                    .style(style),
                    row,
                );
                self.hit(row, Hit::Menu(level, i));
                // The mark and the blanks around it (" [●] "), so it is not a narrow target.
                if Self::menu_mark(act).is_some() {
                    let mark = Rect {
                        width: row.width.min(5),
                        ..row
                    };
                    self.hit(mark, Hit::MenuMark(level, i));
                }
            }
        }
        self.menu_parents = parents;
    }
    fn render_modal(&mut self, f: &mut Frame, area: Rect) {
        let p = self.pal;
        let Some(modal) = self.modal.take() else {
            self.menu_parents.clear();
            return;
        };
        if !matches!(modal, Modal::Menu { .. }) {
            self.menu_parents.clear();
        }
        let boxed = |f: &mut Frame, r: Rect, title: &str| {
            f.render_widget(Clear, r);
            f.render_widget(
                Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" {title} "))
                    .style(Style::default().fg(p.text).bg(p.raised))
                    .border_style(Style::default().fg(p.accent)),
                r,
            );
        };
        match &modal {
            Modal::WebQr(Err(error)) => {
                let r = centered(area, 80, 12);
                boxed(f, r, "Phone login failed · Escape closes");
                let text = format!(
                    "{error}\n\nCheck [web] listen/docs_listen and token_file. The token file must be the one the running listener uses.\n\nFix the configuration, close this box and try the QR shortcut again."
                );
                f.render_widget(
                    Paragraph::new(text).wrap(ratatui::widgets::Wrap { trim: true }),
                    r.inner(ratatui::layout::Margin {
                        horizontal: 2,
                        vertical: 1,
                    }),
                );
            }
            Modal::WebQr(Ok(login)) => {
                let width = login.rows.first().map(|r| r.chars().count()).unwrap_or(0) as u16;
                let height = login.rows.len() as u16;
                let r = centered(area, width + 4, height + 6);
                boxed(f, r, "Phone login · Escape closes");
                let inner = r.inner(ratatui::layout::Margin {
                    horizontal: 2,
                    vertical: 1,
                });
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let expired = now >= login.expires;
                if area.width < width + 4 || area.height < height + 6 {
                    f.render_widget(
                        Paragraph::new("Enlarge the terminal to show the QR code."),
                        inner,
                    );
                } else if expired {
                    f.render_widget(
                        Paragraph::new("Code expired. Close and request another QR."),
                        inner,
                    );
                } else {
                    let mut lines: Vec<Line> = login
                        .rows
                        .iter()
                        .map(|row| {
                            Line::styled(
                                row.clone(),
                                Style::default().fg(Color::Black).bg(Color::White),
                            )
                        })
                        .collect();
                    lines.push(Line::from(format!(
                        "Scan within {} seconds",
                        login.expires - now
                    )));
                    if login.loopback {
                        lines.push(Line::from("Loopback: a phone cannot reach this listener."));
                    }
                    f.render_widget(Paragraph::new(lines), inner);
                }
            }
            Modal::Help => {
                let mut lines: Vec<Line> = vec![
                    Line::from(
                        "Mouse: click a project, agent or tab to open it; + adds a tab with a shell; right-click or double-click an agent for",
                    ),
                    Line::from(
                        "restart, stop, start and remove; drag the sidebar edge; wheel scrolls the terminal.",
                    ),
                    Line::from(
                        "Some terminals (MATE Terminal) keep the right button: double-click or press ctrl+b m.",
                    ),
                    Line::from(
                        "Cells: a tab holds up to four; a split opens a shell in the project's folder. Right-click a cell for Split, New tab, Close; in MATE double-click an empty spot or the title's ▾. Double-click a name copies it, triple-click a row; × closes a cell. Right-click a tab to pin it (agents then leave it alone) or close it.",
                    ),
                    Line::from(
                        "States (● idle or working, ! waiting for you, × exited, ○ stopped) are read from",
                    ),
                    Line::from("the screen: a best guess that can lag a moment."),
                    Line::from(""),
                ];
                let mut entries: Vec<(String, &str)> = ACTIONS
                    .iter()
                    .map(|(_, _, action, text)| (self.keys.label(*action), *text))
                    .filter(|(label, _)| !label.is_empty())
                    .collect();
                entries.push((format!("{} 1…9", self.keys.prefix.label()), "Tab 1 to 9"));
                entries.push((
                    format!("{} {}", self.keys.prefix.label(), self.keys.prefix.label()),
                    "Send the prefix key itself to the agent",
                ));
                // One column when it fits, else two, so every shortcut stays on a short screen.
                let two = lines.len() + entries.len() + 6 > area.height as usize;
                let width = if two { area.width.min(120) } else { 90 };
                let column = (width.saturating_sub(4) / 2) as usize;
                let entry = |(key, text): &(String, &str), room: usize| {
                    vec![
                        Span::styled(format!("{key:>18}  "), Style::default().fg(p.accent)),
                        Span::raw(fit(text, room.saturating_sub(20))),
                    ]
                };
                if two {
                    lines.clear();
                    let half = entries.len().div_ceil(2);
                    for i in 0..half {
                        let mut spans = entry(&entries[i], column);
                        if let Some(right) = entries.get(i + half) {
                            let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
                            spans.push(Span::raw(" ".repeat(column.saturating_sub(used))));
                            spans.extend(entry(right, column));
                        }
                        lines.push(Line::from(spans));
                    }
                } else {
                    for e in &entries {
                        lines.push(Line::from(entry(e, usize::MAX)));
                    }
                }
                lines.push(Line::from(
                    "Dock: n/p or 1-9 tabs; Tab/Shift+Tab panes; arrows edge.",
                ));
                lines.push(Line::from(
                    "Dock: Space centre; t join tab; Enter drop; Esc cancel.",
                ));
                lines.push(Line::from(""));
                let src = if self.keys.source.is_empty() {
                    "~/.config/pctl/config.toml (not created yet)".to_string()
                } else {
                    self.keys.source.clone()
                };
                lines.push(Line::from(Span::styled(
                    format!("Change shortcuts in {src}, under [keys] (new_agent there is read as new_shell)."),
                    Style::default().fg(p.muted),
                )));
                // A short screen has no room for the intro lines; keep the right-button hint there.
                let last = if two {
                    "Some terminals (MATE Terminal) keep the right button: double-click or press ctrl+b m."
                        .to_string()
                } else {
                    quips::tip(self.keys.wit).to_string()
                };
                lines.push(Line::from(Span::styled(last, Style::default().fg(p.muted))));
                let h = lines.len() as u16 + 2;
                let r = centered(area, width, h);
                boxed(f, r, "Shortcuts");
                f.render_widget(Paragraph::new(lines), inner(r));
            }
            Modal::Rename {
                text, at, fresh, ..
            } => {
                let r = centered(area, 44.min(area.width), 5);
                boxed(f, r, "Rename tab");
                let i = inner(r);
                let (shown, col, skip) = line::view(text, *at, i.width as usize);
                let style = if *fresh {
                    Style::default().fg(p.muted)
                } else {
                    Style::default().fg(p.text)
                };
                let row = Rect { height: 1, ..i };
                f.render_widget(Paragraph::new(Span::styled(shown, style)), row);
                f.set_cursor_position((i.x + (col as u16).min(i.width.saturating_sub(1)), i.y));
                self.hit(row, Hit::RenameText(i.x, skip));
                self.buttons(
                    f,
                    Rect {
                        y: i.y + 2,
                        height: 1,
                        ..i
                    },
                    "Rename",
                );
            }
            Modal::Confirm {
                text,
                button,
                scroll,
                ..
            } => {
                let w = text.chars().count().saturating_add(6).clamp(40, 72) as u16;
                let width = inner(Rect::new(0, 0, w.min(area.width), 1)).width.max(1) as usize;
                // At spaces: only a word longer than the line is split.
                let lines = pdf::wrap_text(text, width as u16);
                let content = lines.join("\n");
                let lines = lines.len().min(u16::MAX as usize) as u16;
                let shown = lines.min(area.height.saturating_sub(6)).max(1);
                let offset = (*scroll).min(lines.saturating_sub(shown));
                let r = centered(area, w, shown + 5);
                boxed(f, r, "Confirm");
                let i = inner(r);
                f.render_widget(
                    Paragraph::new(content).scroll((offset, 0)),
                    Rect {
                        height: shown + 1,
                        ..i
                    },
                );
                self.buttons(
                    f,
                    Rect {
                        y: i.y + shown + 1,
                        height: 1,
                        ..i
                    },
                    button,
                );
            }
            Modal::Menu { .. } => self.render_menus(f, area, &modal),
            Modal::Form(form) => {
                let h = form.fields.len() as u16 * 2 + 6;
                let r = centered(area, 76, h);
                boxed(
                    f,
                    r,
                    if let Some(Act::RenameProject(x, _) | Act::RenameSession(x, _)) = &form.rename
                    {
                        format!("Rename {}", x.name)
                    } else if form.root.is_some() {
                        "Reconnect root (sessions are not moved)".into()
                    } else if form.on.is_empty() {
                        "New project".into()
                    } else {
                        format!("New project on {}", self.label(&form.on))
                    }
                    .as_str(),
                );
                let i = inner(r);
                let mut y = i.y;
                for (n, field) in form.fields.iter().enumerate() {
                    let focused = n == form.focus;
                    let label = Span::styled(
                        format!("{:>9}  ", field.label),
                        Style::default().fg(if focused { p.accent } else { p.muted }),
                    );
                    if field.choices.is_empty() {
                        let (shown, col, skip) =
                            line::view(&field.value, field.at, i.width.saturating_sub(11) as usize);
                        let value = if field.value.is_empty() && !focused {
                            Span::styled(field.hint, Style::default().fg(p.muted))
                        } else {
                            Span::raw(shown)
                        };
                        let row = Rect {
                            x: i.x,
                            y,
                            width: i.width,
                            height: 1,
                        };
                        f.render_widget(
                            Paragraph::new(Line::from(vec![label, value])).style(
                                Style::default().bg(if focused { p.panel } else { p.raised }),
                            ),
                            row,
                        );
                        self.hit(row, Hit::Field(n, i.x + 11, skip));
                        if focused {
                            let cx = i.x + 11 + col as u16;
                            f.set_cursor_position((cx.min(i.x + i.width - 1), y));
                        }
                    } else {
                        f.render_widget(
                            Paragraph::new(Line::from(label)),
                            Rect {
                                x: i.x,
                                y,
                                width: 11,
                                height: 1,
                            },
                        );
                        let mut x = i.x + 11;
                        for (j, c) in field.choices.iter().enumerate() {
                            let on = *c == field.value;
                            let text = format!(" {} {c} ", if on { "●" } else { "○" });
                            let w = text.chars().count() as u16;
                            let b = Rect {
                                x,
                                y,
                                width: w.min(i.x + i.width - x),
                                height: 1,
                            };
                            f.render_widget(
                                Paragraph::new(text).style(if on {
                                    Style::default().fg(p.ink).bg(p.accent)
                                } else {
                                    Style::default().fg(p.text)
                                }),
                                b,
                            );
                            self.hit(b, Hit::Choice(n, j));
                            x += w + 1;
                        }
                    }
                    y += 2;
                }
                if !form.error.is_empty() {
                    f.render_widget(
                        Paragraph::new(form.error.clone()).style(Style::default().fg(p.danger)),
                        Rect {
                            x: i.x,
                            y,
                            width: i.width,
                            height: 1,
                        },
                    );
                }
                self.buttons(
                    f,
                    Rect {
                        x: i.x,
                        y: y + 1,
                        width: i.width,
                        height: 1,
                    },
                    if form.rename.is_some() {
                        "Rename"
                    } else if form.root.is_some() {
                        "Reconnect root"
                    } else {
                        "Add project"
                    },
                );
                // A new project's folder can be picked from a list of the folders there.
                if form.root.is_none() && form.rename.is_none() {
                    let b = Rect {
                        x: i.x + 25,
                        y: y + 1,
                        width: 10.min(i.width.saturating_sub(25)),
                        height: 1,
                    };
                    f.render_widget(
                        Paragraph::new(" Browse… ").style(Style::default().fg(p.text).bg(p.panel)),
                        b,
                    );
                    self.hit(b, Hit::Browse);
                }
            }
        }
        self.modal = Some(modal);
    }
    fn buttons(&mut self, f: &mut Frame, r: Rect, ok: &str) {
        let p = self.pal;
        let ok = format!(" {ok} ");
        let w = ok.chars().count() as u16;
        let a = Rect {
            width: w.min(r.width),
            ..r
        };
        let c = Rect {
            x: r.x + w + 2,
            width: 8.min(r.width.saturating_sub(w + 2)),
            ..r
        };
        f.render_widget(
            Paragraph::new(ok).style(
                Style::default()
                    .fg(p.ink)
                    .bg(p.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            a,
        );
        f.render_widget(
            Paragraph::new(" Cancel ").style(Style::default().fg(p.text).bg(p.panel)),
            c,
        );
        self.hit(a, Hit::Submit);
        self.hit(c, Hit::Cancel);
    }
}

/// Names typed in the app: they become msg addresses and folder names, so keep them plain.
fn plain_name(n: &str) -> bool {
    !n.starts_with(['.', '-'])
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}
fn fit(s: &str, w: usize) -> String {
    if s.chars().count() <= w {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(w.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}
fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let (w, h) = (w.min(area.width), h.min(area.height));
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 3,
        width: w,
        height: h,
    }
}
fn inner(r: Rect) -> Rect {
    Rect {
        x: r.x + 2,
        y: r.y + 1,
        width: r.width.saturating_sub(4),
        height: r.height.saturating_sub(2),
    }
}

/// The characters in these spans.
fn spans_width(spans: &[Span]) -> usize {
    spans.iter().map(|s| s.content.chars().count()).sum()
}
/// These spans cut to `room` characters: the span that runs past it ends with "…" and the rest go.
fn cut_spans<'a>(spans: Vec<Span<'a>>, room: usize) -> Vec<Span<'a>> {
    if spans_width(&spans) <= room {
        return spans;
    }
    let mut kept = Vec::new();
    let mut used = 0;
    for span in spans {
        let n = span.content.chars().count();
        if used + n < room {
            used += n;
            kept.push(span);
        } else {
            let rest: String = span
                .content
                .chars()
                .take(room.saturating_sub(used + 1))
                .collect();
            kept.push(Span::styled(format!("{rest}…"), span.style));
            break;
        }
    }
    kept
}
/// The status line's text in `room` columns: the mode badge (the first span), the label of the agent
/// or document, a live notice (or the prefix hint) and a waiting quip. A notice keeps its whole text:
/// the label is what is cut, with "…", and goes altogether when fewer than `MIN_LABEL` columns are left
/// for it; the quip takes what is left after the notice.
fn fit_status<'a>(
    mut left: Vec<Span<'a>>,
    notice: Option<Span<'a>>,
    quip: Option<Span<'a>>,
    room: usize,
) -> Vec<Span<'a>> {
    const MIN_LABEL: usize = 14;
    let Some(notice) = notice else {
        left.extend(quip);
        return cut_spans(left, room);
    };
    let badge = left.remove(0);
    let (badge_w, notice_w) = (
        badge.content.chars().count(),
        notice.content.chars().count(),
    );
    if badge_w + notice_w > room {
        // Not even the notice fits: it is cut, nothing else shows.
        return cut_spans(vec![badge, notice], room);
    }
    let label_room = room - badge_w - notice_w;
    let mut out = vec![badge];
    if spans_width(&left) <= label_room {
        out.extend(left);
    } else if label_room >= MIN_LABEL {
        out.extend(cut_spans(left, label_room));
    }
    let used = spans_width(&out) + notice_w;
    out.push(notice);
    if let Some(q) = quip {
        out.extend(cut_spans(vec![q], room.saturating_sub(used)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn a_pane_that_keeps_writing_the_same_status_is_read_less_and_less_often() {
        let mut gap = None;
        let mut seen = vec![];
        for _ in 0..6 {
            gap = Some(status_gap(gap, false));
            seen.push(gap.unwrap().as_millis());
        }
        assert_eq!(seen, [40, 80, 160, 160, 160, 160]);
        assert_eq!(
            status_gap(gap, true),
            STATUS_GAP,
            "a change reads soon again"
        );
    }
    #[test]
    fn a_list_needs_reading_again_on_time_alone_only_with_a_kept_tell() {
        let list = |s: Value| json!({"sessions": [{"name": "a"}, s]});
        assert!(!time_matters(&list(json!({"name": "b", "tell_queue": 0}))));
        assert!(!time_matters(&json!({"error": "no server"})));
        assert!(!time_matters(&list(
            json!({"name": "b", "recent_person_input": true, "tell_queue": 0})
        )));
        assert!(time_matters(&list(json!({"name": "b", "tell_queue": 2}))));
    }

    #[test]
    fn an_uncertain_bridge_row_is_away_until_the_owner_reports_idle() {
        let mut app = app_with(&[]);
        for status in ["unknown", "idle"] {
            let answer = json!({"sessions": [{"name": "worker", "project": "p", "status": status}],
                "projects": [{"name": "p", "root": "/"}], "connected": true});
            assert_eq!(time_matters(&answer), status == "unknown");
            app.apply(Update::from_list("", Ok(answer)));
            let a = app.agents.iter().find(|a| a.name == "worker").unwrap();
            assert_eq!(
                app.agent_glyph(a),
                app.glyph(if status == "unknown" { "away" } else { "idle" })
            );
        }
    }

    #[test]
    fn only_verified_harness_markers_identify_a_caller() {
        for marker in ["CLAUDECODE", "CODEX_THREAD_ID", "OPENCODE_SESSION_ID"] {
            assert!(harness_caller(|k| k == marker));
        }
        for global in [
            "OPENCODE_EXPERIMENTAL_CODE_MODE",
            "OPENCODE_CONFIG_CONTENT",
            "TERM",
            "HOME",
        ] {
            assert!(!harness_caller(|k| k == global));
        }
        assert!(!harness_caller(|_| false));
    }

    #[test]
    fn account_home_falls_back_to_home_or_skips_ancestry_when_both_are_missing() {
        let account = PathBuf::from("/account");
        let fallback = std::ffi::OsString::from("/fallback");
        assert_eq!(
            home_with_fallback(Some(account.clone()), Some(fallback.clone())),
            Some(account)
        );
        assert_eq!(
            home_with_fallback(None, Some(fallback)),
            Some(PathBuf::from("/fallback"))
        );
        assert_eq!(home_with_fallback(None, None), None);
        assert_eq!(home_with_fallback(None, Some("relative".into())), None);
        assert_eq!(home_with_fallback(None, Some("".into())), None);
    }

    #[test]
    fn shared_app_targets_follow_paths_not_the_environment_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let state = home.join(".local/state/pctl");
        let machines = home.join(".config/pctl/machines");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(machines.parent().unwrap()).unwrap();
        std::fs::write(&machines, "").unwrap();
        assert_eq!(shared_target(&state, None, home), Some("default state"));
        assert_eq!(
            shared_target(home, Some(&machines), home),
            Some("saved machines")
        );
        assert_eq!(
            shared_target(home, Some(&home.join("private/machines")), home),
            None
        );
        let alias = home.join("alias");
        std::os::unix::fs::symlink(&state, &alias).unwrap();
        assert_eq!(shared_target(&alias, None, home), Some("default state"));
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&machines, &alias).unwrap();
        assert_eq!(
            shared_target(home, Some(&alias), home),
            Some("saved machines")
        );
    }

    // Only the unit-test executable accepts the fake account home used by the private tmux suite.
    #[test]
    #[ignore = "entry point for tests/app_guard_integration.py"]
    fn app_guard_fixture() {
        let state = std::env::var_os("PCTL_TEST_STATE").expect("fixture state");
        let tmux = std::env::var_os("PCTL_TEST_TMUX").expect("fixture tmux");
        let core = Core {
            state: state.into(),
            tmux: tmux.into(),
            allow_shell_creation: true,
        };
        let result = preflight(&core)
            .and_then(|_| Core::new(core.state, core.tmux))
            .and_then(|core| run(&core));
        match result {
            Ok(()) => println!("FIXTURE_APP_EXITED"),
            Err(e) => println!("FIXTURE_APP_REFUSED: {e:#}"),
        }
    }
    #[test]
    #[ignore = "entry point for tests/unlock_review_integration.py"]
    fn stripped_actor_fixture() {
        let core = Core::new(
            std::env::var_os("PCTL_TEST_STATE").unwrap().into(),
            std::env::var_os("PCTL_TEST_TMUX").unwrap().into(),
        )
        .unwrap();
        let request = serde_json::from_str(&std::env::var("PCTL_TEST_ACT").unwrap()).unwrap();
        let mut app = App::for_terminal(&core, ThemeName::Portal, Keymap::load().0);
        app.act_on(&core, "", request, String::new(), Then::Nothing);
        assert!(app.notice.is_empty(), "REFUSED: {}", app.notice);
    }
    #[test]
    #[ignore = "entry point for tests/theme_terminal_integration.py"]
    fn terminal_background_panic_fixture() {
        let _guard = TerminalGuard::enter().unwrap();
        write_background(
            &mut io::stdout(),
            ThemeName::Portal.device_palette(false).bg,
        )
        .unwrap();
        panic!("synthetic terminal cleanup panic");
    }
    #[test]
    fn viewer_background_keeps_profile_themes_and_encodes_only_colours() {
        let mut bytes = vec![];
        let light = ThemeName::Portal.device_palette(false);
        write_background(&mut bytes, viewer_background(&light)).unwrap();
        write_background(&mut bytes, Color::Reset).unwrap();
        assert_eq!(bytes, b"\x1b]11;#f6f9f0\x1b\\\x1b]111\x1b\\");
        for theme in [ThemeName::Classic, ThemeName::Mono] {
            assert_eq!(viewer_background(&theme.palette()), Color::Reset);
        }
        let mut custom = light;
        custom.term_bg = Color::Reset;
        assert_eq!(viewer_background(&custom), Color::Reset);
    }
    #[test]
    fn classic_and_mono_paint_one_ground() {
        use ratatui::{Terminal, backend::TestBackend};
        // A terminal draws ANSI black and its own background differently (Ghostty's defaults
        // #1d1f21 and #282c34), so a mix shows as grey cells beside black ones.
        for theme in [ThemeName::Classic, ThemeName::Mono] {
            let mut app = app_with(&["a", "b"]);
            app.pal = theme.palette();
            let mut term = Terminal::new(TestBackend::new(80, 25)).unwrap();
            term.draw(|f| app.render(f)).unwrap();
            let buffer = term.backend().buffer();
            let black: Vec<_> = buffer
                .content
                .iter()
                .enumerate()
                .filter(|(_, c)| c.bg == Color::Black)
                .map(|(i, _)| buffer.pos_of(i))
                .collect();
            assert!(
                black.is_empty(),
                "{theme:?}: {} black cells, first {:?}",
                black.len(),
                &black[..black.len().min(5)]
            );
        }
    }

    #[test]
    fn an_image_goes_in_pieces_then_the_set_then_the_key() {
        // Two whole pieces and a short one, so a piece boundary and a remainder both show.
        let png: Vec<u8> = (0..CLIP_PIECE * 2 + 5).map(|i| (i % 251) as u8).collect();
        let ops = clip_ops("a", "run-1", &png);
        assert_eq!(ops.len(), 3 + 2);
        let mut joined = vec![];
        for (i, op) in ops.iter().take(3).enumerate() {
            assert_eq!(
                (op["op"].as_str(), op["seq"].as_u64()),
                (Some("clip_put"), Some(i as u64))
            );
            let piece = term::unbase64(op["data"].as_str().expect("data")).expect("base64");
            assert!(piece.len() <= CLIP_PIECE);
            joined.extend(piece);
        }
        assert_eq!(joined, png);
        assert_eq!(ops[3]["op"], "clip_set");
        assert_eq!(ops[3]["bytes"], png.len());
        assert_eq!(ops[4]["keys"], json!([{"literal": false, "key": "C-v"}]));
        assert!(ops.iter().all(|o| o["agent"] == "a" && o["run"] == "run-1"));
        // Each request line stays under the bridge's 1 MiB line limit.
        assert!(ops.iter().all(|o| o.to_string().len() < 1 << 20));
        assert_eq!(clip_ops("a", "r", &[1]).len(), 3, "one byte is one piece");
    }

    fn agent_on(machine: &str, name: &str, status: &str) -> Agent {
        Agent {
            machine: machine.into(),
            name: name.into(),
            agent_id: format!("id-{name}"),
            project: "p".into(),
            status: status.into(),
            harness: String::new(),
            stale: false,
            pane: Some("%1".into()),
            run: Some("r".into()),
            queued: 0,
            typing: false,
            mixed: false,
            stalled: false,
            over_budget: false,
            quiet: 0,
            viewer: false,
            main: None,
            main_target: None,
            cwd: String::new(),
            update: None,
        }
    }
    fn agent(name: &str, status: &str) -> Agent {
        agent_on("", name, status)
    }
    #[test]
    fn a_finished_worker_quiet_for_an_hour_is_marked_and_the_main_and_readers_are_not() {
        let mut w = agent("w1", "idle");
        assert_eq!(idle_mark(&w), "", "a fresh worker has no mark");
        w.quiet = 3 * 3600 + 5;
        assert_eq!(idle_mark(&w), " zz3h");
        w.quiet = 3599;
        assert_eq!(idle_mark(&w), "");
        w.quiet = 90_000;
        assert_eq!(idle_mark(&w), " zz1d");
        w.status = "working".into();
        assert_eq!(
            idle_mark(&w),
            "",
            "only an idle session is a finished worker"
        );
        w.status = "idle".into();
        w.main = Some(true);
        assert_eq!(idle_mark(&w), "", "the main is not marked");
        w.main = Some(false);
        w.viewer = true;
        assert_eq!(idle_mark(&w), "", "a reader is not marked");
    }
    fn statuses(pairs: &[(&str, &str)]) -> HashMap<Id, String> {
        pairs
            .iter()
            .map(|(n, s)| (Id::new("", n), s.to_string()))
            .collect()
    }
    fn a_id(name: &str) -> Id {
        Id::new("", name)
    }
    #[test]
    fn only_an_agent_this_app_saw_working_is_announced() {
        // The first update after start announces nothing, and neither does an agent first seen now.
        assert!(notifications(&statuses(&[]), &[agent("a", "idle")], None).is_empty());
        assert!(
            notifications(
                &statuses(&[("other", "working")]),
                &[agent("a", "idle")],
                None
            )
            .is_empty()
        );
        assert_eq!(
            notifications(&statuses(&[("a", "working")]), &[agent("a", "idle")], None),
            vec![(a_id("a"), "done", false)]
        );
        assert_eq!(
            notifications(
                &statuses(&[("a", "working")]),
                &[agent("a", "blocked")],
                None
            ),
            vec![(a_id("a"), "needs you", true)]
        );
        // Idle to idle, and anything that was not working, says nothing.
        assert!(notifications(&statuses(&[("a", "idle")]), &[agent("a", "idle")], None).is_empty());
        assert!(
            notifications(&statuses(&[("a", "blocked")]), &[agent("a", "idle")], None).is_empty()
        );
        // The agent on screen is the one being looked at already.
        assert!(
            notifications(
                &statuses(&[("a", "working")]),
                &[agent("a", "idle")],
                Some(&a_id("a"))
            )
            .is_empty()
        );
    }
    #[test]
    fn the_same_name_on_two_computers_is_two_agents() {
        // "a" was working here and on host-b; only host-b's finished.
        let mut before = statuses(&[("a", "working")]);
        before.insert(Id::new("host-b", "a"), "working".into());
        let now = [
            agent_on("", "a", "working"),
            agent_on("host-b", "a", "idle"),
        ];
        assert_eq!(
            notifications(&before, &now, None),
            vec![(Id::new("host-b", "a"), "done", false)]
        );
        // Looking at this computer's "a" does not hide host-b's.
        assert_eq!(notifications(&before, &now, Some(&a_id("a"))).len(), 1);
    }
    #[test]
    fn notices_are_rate_limited_per_agent() {
        let t = Instant::now();
        assert!(may_notify(None, t));
        assert!(!may_notify(Some(t), t + Duration::from_secs(9)));
        assert!(may_notify(Some(t), t + Duration::from_secs(10)));
    }
    #[test]
    fn a_notice_carries_a_plain_name_and_a_bell_only_when_blocked() {
        assert_eq!(
            notice_sequence("proj-main", "done", false),
            "\x1b]777;notify;pctl;proj-main: done\x07"
        );
        assert_eq!(
            notice_sequence("a;b\x1b\x07c", "needs you", true),
            "\x1b]777;notify;pctl;abc: needs you\x07\x07"
        );
        assert_eq!(sanitize("x;y\x0bz\tc"), "xyzc");
    }
    #[test]
    fn the_wheel_goes_to_a_full_screen_program_as_its_own_input() {
        assert_eq!(
            wheel_input(true, 4, 9, true, true),
            vec![(true, "\x1b[<64;5;10M".to_string())]
        );
        assert_eq!(
            wheel_input(false, 0, 0, true, true),
            vec![(true, "\x1b[<65;1;1M".to_string())]
        );
        assert_eq!(
            wheel_input(true, 4, 9, false, false),
            vec![(false, "Up".to_string()); 3]
        );
        assert_eq!(
            wheel_input(false, 4, 9, false, true),
            vec![(false, "Down".to_string()); 3]
        );
        assert!(wheel_input(true, 4, 9, true, false).is_empty());
    }
    #[test]
    fn a_mouse_cell_maps_through_the_pane_offset_and_the_scroll() {
        let t = Rect::new(27, 1, 10, 5);
        assert_eq!(view_cell(t, 0, 20, 28, 2), (1, 1));
        assert_eq!(
            view_cell(t, 10, 20, 28, 2),
            (11, 1),
            "scrolled back, a screen row holds an older line"
        );
        assert_eq!(view_cell(t, 0, 20, 5, 2), (1, 0), "left of the view clamps");
        assert_eq!(view_cell(t, 0, 20, 99, 2), (1, 9), "right of it clamps");
        assert_eq!(view_cell(t, 0, 0, 99, 99), (0, 9), "with no rows yet");
    }
    #[test]
    fn the_app_the_person_uses_is_the_one_that_sizes_the_panes() {
        let root = tempfile::tempdir().unwrap();
        let core = Core::new(root.path().join("state"), "/not/tmux".into()).unwrap();
        let (mut a, mut b) = (
            App::new(ThemeName::ALL[0], Keymap::defaults()),
            App::new(ThemeName::ALL[0], Keymap::defaults()),
        );
        assert!(
            a.is_active(&core) && b.is_active(&core),
            "nobody has said yet"
        );
        a.become_active(&core, true);
        assert!(a.is_active(&core) && !b.is_active(&core));
        core.set_app_active("web-device-w1", None, "w1", false)
            .unwrap();
        assert!(
            a.is_active(&core),
            "ordinary web activity cannot take sizing"
        );
        core.set_app_active("web-device-w1", None, "w1", true)
            .unwrap();
        assert!(
            !a.is_active(&core),
            "the person explicitly took the size on the web"
        );
        a.claimed = Instant::now();
        a.handle(
            &core,
            Event::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
        );
        assert!(
            a.is_active(&core),
            "next native input takes it back inside the throttle"
        );
        // A key right after is not written again (twice a second at most); the other app's
        // window gaining focus is, at once, and alone is enough.
        b.handle(&core, Event::FocusGained);
        assert!(b.is_active(&core) && !a.is_active(&core));
        a.claimed -= CLAIM_EVERY;
        a.handle(
            &core,
            Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
        );
        assert!(a.is_active(&core), "typing");
        b.handle(&core, Event::Resize(80, 24));
        assert!(b.is_active(&core), "its window was resized");
        a.claimed -= CLAIM_EVERY;
        a.handle(
            &core,
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 1,
                row: 1,
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert!(a.is_active(&core), "the wheel");
        b.claimed -= CLAIM_EVERY;
        b.handle(
            &core,
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column: 1,
                row: 1,
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert!(
            !b.is_active(&core),
            "moving the pointer over it is not using it"
        );
        b.handle(&core, Event::Paste("p".into()));
        assert!(b.is_active(&core), "a paste");
    }
    #[test]
    fn a_theme_chosen_elsewhere_shows_in_a_running_app() {
        let root = tempfile::tempdir().unwrap();
        let core = Core::new(root.path().join("state"), "/not/tmux".into()).unwrap();
        let mut app = App::new(core.theme().unwrap(), Keymap::defaults());
        // The file is looked at once a second: each look below is a second after the one before.
        let look = |app: &mut App| {
            app.theme_checked = Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or(app.theme_checked);
            app.follow_theme(&core)
        };
        assert!(!look(&mut app), "nothing changed");
        core.set_theme(ThemeName::Nebula).unwrap();
        assert!(
            !app.follow_theme(&core),
            "not within a second of the last look"
        );
        assert!(look(&mut app));
        assert_eq!(app.theme, ThemeName::Nebula);
        assert_eq!(app.pal.bg, ThemeName::Nebula.palette().bg);
        assert!(!look(&mut app), "seen once");
    }
    #[test]
    fn appearance_changes_recolour_portal_but_keep_fixed_and_custom_themes() {
        let root = tempfile::tempdir().unwrap();
        let core = Core::new(root.path().join("state"), "/not/tmux".into()).unwrap();
        let mut app = App::new(ThemeName::Portal, Keymap::defaults());
        let (tx, rx) = mpsc::channel();
        app.appearance = Some(rx);
        tx.send(false).unwrap();
        assert!(app.follow_theme(&core));
        assert_eq!(app.pal, ThemeName::Portal.device_palette(false));
        app.custom = Some("mine".into());
        tx.send(true).unwrap();
        assert!(!app.follow_theme(&core));
        assert_eq!(app.custom.as_deref(), Some("mine"));
        app.custom = None;
        app.theme = ThemeName::Nebula;
        app.pal = app.theme.palette();
        core.save_viewer_theme(app.theme).unwrap();
        tx.send(false).unwrap();
        assert!(!app.follow_theme(&core));
        assert_eq!(app.pal, ThemeName::Nebula.palette());
    }
    #[test]
    fn names_typed_in_the_app_are_plain() {
        for ok in ["proj-main", "My_Project2", "a.b"] {
            assert!(super::plain_name(ok), "{ok}");
        }
        for bad in ["PS1='$ '; clear", "a b", "-x", ".hidden", "a/b", "한글"] {
            assert!(!super::plain_name(bad), "{bad}");
        }
    }
    fn main_focus_fixture() -> (App, u32, Id, String) {
        let mut app = app_with(&["chosen", "replacement"]);
        app.settle_tabs(&p());
        for a in &mut app.agents {
            a.main_target = Some(("P".into(), a.name.clone()));
            a.main = Some(a.name == "chosen");
        }
        app.docs = vec![doc_row("focus-doc", "gone", false)];
        let cell = app
            .split(Dir::Right)
            .expect("document cell beside visible target");
        let d = app.docs[0].clone();
        app.put_doc(cell, &d);
        let doc = Id::new("", "focus-doc");
        let token = "token".to_string();
        app.panes
            .get_mut(&cell)
            .unwrap()
            .doc
            .as_mut()
            .unwrap()
            .focus_request = Some(token.clone());
        (app, cell, doc, token)
    }
    #[test]
    fn main_pending_focus_does_not_override_sidebar_keyboard() {
        let (mut app, cell, doc, token) = main_focus_fixture();
        app.in_sidebar = true;
        app.finish(
            Task::FocusMain(cell, doc, token),
            Ok(json!({"project_id":"P","agent_id":"chosen"})),
        );
        assert!(
            app.in_sidebar,
            "late main lookup stole keyboard focus from sidebar"
        );
        assert!(
            app.is_doc_cell(cell),
            "late lookup replaced the document while person used sidebar"
        );
    }
    #[test]
    fn main_pending_focus_refuses_known_reassigned_main() {
        let (mut app, cell, doc, token) = main_focus_fixture();
        for a in &mut app.agents {
            a.main = Some(a.name == "replacement");
        }
        app.finish(
            Task::FocusMain(cell, doc, token),
            Ok(json!({"project_id":"P","agent_id":"chosen"})),
        );
        assert_eq!(
            app.focused(),
            cell,
            "delayed answer focused chosen after newer rows reassigned main"
        );
    }

    #[test]
    fn main_unavailable_focus_has_explanation() {
        let (mut app, cell, doc, token) = main_focus_fixture();
        app.finish(
            Task::FocusMain(cell, doc, token),
            Ok(json!({"project_id":"P","main_agent_id":"missing","agent_id":null,"name":null})),
        );
        assert!(
            app.notice.contains("unavailable"),
            "unavailable main should be explained, got {:?}",
            app.notice
        );
    }

    #[test]
    fn main_focus_refuses_wrong_project_and_cancelled_request() {
        let (mut app, cell, doc, token) = main_focus_fixture();
        app.finish(
            Task::FocusMain(cell, doc.clone(), token.clone()),
            Ok(json!({"project_id":"other","agent_id":"chosen"})),
        );
        assert_eq!(app.focused(), cell);
        let dir = tempfile::tempdir().unwrap();
        let core = Core {
            state: dir.path().into(),
            tmux: "/unused".into(),
            allow_shell_creation: true,
        };
        app.handle(&core, Event::FocusLost);
        app.finish(
            Task::FocusMain(cell, doc, token),
            Ok(json!({"project_id":"P","agent_id":"chosen"})),
        );
        assert_eq!(app.focused(), cell);
    }
    #[test]
    fn main_focus_target_on_another_tab_preserves_document_and_cells() {
        let (mut app, cell, doc, token) = main_focus_fixture();
        let target = app.cell_of(&a_id("chosen")).unwrap().2;
        // The target's existing cell is on another tab, as in the normal worker layout.
        let loc = app.cell_home(target).unwrap();
        let target_cell = app.panes.remove(&target).unwrap();
        app.tabs.get_mut(&loc.0).unwrap().remove_cell(target);
        let mut tree = Tree::new(target);
        tree.focus = 0;
        app.tabs
            .get_mut(&p())
            .unwrap()
            .list
            .push(tabs::Tab::new("other", tree));
        app.panes.insert(target, target_cell);
        app.finish(
            Task::FocusMain(cell, doc, token),
            Ok(json!({"project_id":"P","agent_id":"chosen"})),
        );
        assert_eq!(app.focused(), target);
        assert!(
            app.is_doc_cell(cell),
            "navigation must preserve the document"
        );
        assert_eq!(app.cell_of(&a_id("chosen")).unwrap().2, target);
        assert!(app.panes[&target].doc.is_none());
    }
    pub(super) fn app_with(names: &[&str]) -> App {
        let mut app = App::new(ThemeName::ALL[0], Keymap::defaults());
        app.term = Rect::new(0, 1, 80, 24);
        // The project is shown before its agents are listed: one empty cell, nothing placed yet.
        app.set_project(Some(Id::new("", "p")));
        app.agents = names.iter().map(|n| agent(n, "idle")).collect();
        app.machines[0].loaded = true;
        app
    }
    #[test]
    fn remote_history_scrolls_from_the_buffer_and_refreshes_at_the_same_offset() {
        let mut app = app_with(&[]);
        let id = app.new_pane(None);
        app.panes.get_mut(&id).unwrap().inner = Rect::new(0, 0, 10, 3);
        let event = |last| {
            json!({"ev":"screen", "rows":format!("6\n7\n{last}"),
            "history":6,"size":[10,3],"alt":false,
            "buffer":{"rows":format!("0\n1\n2\n3\n4\n5\n6\n7\n{last}"),
            "above":6,"scroll":0,"width":10,"height":3}})
        };
        app.apply_push(id, &event("8"));
        app.scroll_to(id, 3);
        assert_eq!(app.panes[&id].view.rows, term::parse_capture("3\n4\n5"));
        app.apply_push(id, &event("new"));
        assert_eq!(app.panes[&id].view.scroll, 3);
        assert_eq!(app.panes[&id].view.rows, term::parse_capture("3\n4\n5"));
        app.scroll_to(id, 0);
        assert_eq!(app.panes[&id].view.rows, term::parse_capture("6\n7\nnew"));
        app.view(id).buffer.as_mut().unwrap().generation += 1;
        app.scroll_to(id, 3);
        assert_eq!(app.panes[&id].view.rows, term::parse_capture("6\n7\nnew"));
        app.blank(id);
        assert!(app.panes[&id].view.buffer.is_none());
    }

    #[test]
    fn remote_history_does_not_reuse_rows_at_another_size_or_overflow_its_offsets() {
        let buffer = RemoteBuffer {
            rows: term::parse_capture("a\nb\nc"),
            above: 0,
            scroll: 0,
            size: (10, 3),
            generation: 0,
        };
        assert!(buffer.window(0, (11, 3)).is_none());
        assert!(buffer.window(usize::MAX, (10, 3)).is_none());
        let buffer = RemoteBuffer {
            above: usize::MAX,
            scroll: 1,
            ..buffer
        };
        assert!(buffer.window(0, (10, 3)).is_none());
    }

    #[test]
    fn pane_navigation_does_not_claim_typing_but_edits_and_modified_keys_do() {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "/not/tmux".into()).unwrap();
        let navigation = [
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::PageUp,
            KeyCode::PageDown,
            KeyCode::Home,
            KeyCode::End,
        ];
        for modifiers in [
            KeyModifiers::NONE,
            KeyModifiers::SHIFT,
            KeyModifiers::ALT,
            KeyModifiers::CONTROL,
        ] {
            for code in navigation.into_iter().chain([
                KeyCode::Char('a'),
                KeyCode::Enter,
                KeyCode::Backspace,
                KeyCode::Delete,
                KeyCode::Tab,
                KeyCode::Esc,
            ]) {
                let mut app = app_with(&["worker"]);
                app.settle_tabs(&p());
                app.send_key(&core, &KeyEvent::new(code, modifiers));
                assert_eq!(
                    app.typed.as_ref().unwrap().typing,
                    modifiers != KeyModifiers::NONE || !navigation.contains(&code),
                    "{code:?} {modifiers:?}"
                );
            }
        }
        let mut app = app_with(&["worker"]);
        app.settle_tabs(&p());
        app.send_key(&core, &key_of(KeyCode::Char('a')));
        app.send_key(&core, &key_of(KeyCode::Left));
        assert!(
            app.typed.as_ref().unwrap().typing,
            "navigation cannot downgrade an editing batch"
        );
    }

    #[test]
    fn remote_input_warm_wait_tracks_typing_not_pointer_input() {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "/not/tmux".into()).unwrap();
        let mut app = app_with(&[]);
        let remote = agent_on("other", "worker", "idle");
        app.queue_input(&core, remote.clone(), true, "wheel".into(), false);
        assert!(
            app.typing_until.is_none(),
            "wheel input must let the loop sleep"
        );
        app.queue_input(&core, remote.clone(), true, "a".into(), true);
        let deadline = app.typing_until.expect("remote typing keeps its warm wait");
        assert!(deadline > Instant::now());
        app.queue_input(&core, remote, true, "wheel".into(), false);
        assert_eq!(
            app.typing_until,
            Some(deadline),
            "a wheel does not extend it"
        );
        app.typed = None;
        app.typing_until = None;
        app.queue_input(&core, agent("local", "idle"), true, "a".into(), true);
        assert!(
            app.typing_until.is_none(),
            "local input uses control notifications"
        );
    }

    #[test]
    fn remote_paste_blocks_later_pointer_and_typing_until_its_answer() {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "/not/tmux".into()).unwrap();
        for typing in [false, true] {
            let mut app = app_with(&[]);
            let remote = agent_on("other", "worker", "idle");
            let (tx, rx) = mpsc::channel();
            app.tasks.push((rx, Task::Paste(remote.clone())));
            app.queue_input(&core, remote, true, "after paste".into(), typing);
            app.flush_typed_when_free(&core);
            assert_eq!(
                app.typed.as_ref().unwrap().keys,
                [(true, "after paste".into())]
            );
            tx.send(Ok(json!({"ok":true}))).unwrap();
            app.tick();
            app.flush_typed_when_free(&core);
            assert!(app.typed.is_none(), "the answer releases the queued batch");
        }
    }

    #[test]
    fn remote_pointer_window_is_bounded_and_typing_waits_for_one_answer() {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "/not/tmux".into()).unwrap();
        for (typing, in_flight, held) in [(false, 1, false), (false, 2, true), (true, 1, true)] {
            let mut app = app_with(&[]);
            let remote = agent_on("other", "worker", "idle");
            let mut senders = vec![];
            for _ in 0..in_flight {
                let (tx, rx) = mpsc::channel();
                senders.push(tx);
                app.tasks.push((rx, Task::Keys(remote.clone())));
            }
            app.queue_input(&core, remote, true, "next".into(), typing);
            app.flush_typed_when_free(&core);
            assert_eq!(
                app.typed.is_some(),
                held,
                "typing={typing}, in_flight={in_flight}"
            );
        }
    }

    #[test]
    fn remote_input_acknowledgements_redraw_only_when_they_show_an_error() {
        for success in [true, false] {
            let mut app = app_with(&[]);
            let (tx, rx) = mpsc::channel();
            app.tasks
                .push((rx, Task::Keys(agent_on("other", "worker", "idle"))));
            tx.send(Ok(json!({"ok":success, "error":"input refused"})))
                .unwrap();
            assert_eq!(app.tick(), !success);
            assert!(app.tasks.is_empty());
            assert_eq!(app.notice.is_empty(), success);
        }
    }
    #[test]
    fn active_claims_waiting_for_the_recorder_are_coalesced() {
        let active = Note::Active("app-a".into(), false);
        assert_eq!(distinct([active.clone(), active.clone()]), [active]);
        assert!(distinct([]).is_empty());
    }
    #[test]
    fn a_cell_is_read_as_soon_as_it_writes_right_after_input_and_at_the_floor_otherwise() {
        let mut app = app_with(&[]);
        let id = app.new_pane(None);
        let floor = |app: &mut App, changed| {
            let before = Instant::now();
            app.scheduled_by_output(id, changed);
            app.panes[&id].view.next.expect("scheduled") - before
        };
        assert!(floor(&mut app, true) >= Duration::from_millis(40));
        assert!(floor(&mut app, false) >= Duration::from_millis(40));
        app.view(id).input_at = Some(Instant::now());
        assert!(floor(&mut app, true) < Duration::from_millis(15));
        assert!(floor(&mut app, false) < Duration::from_millis(15));
        app.view(id).input_at = Instant::now().checked_sub(FOLLOW_INPUT);
        assert!(floor(&mut app, false) >= Duration::from_millis(15));
    }
    fn in_cells(app: &App) -> Vec<Option<String>> {
        app.tree()
            .leaves()
            .iter()
            .map(|id| {
                let p = &app.panes[*id];
                p.agent
                    .as_ref()
                    .map(|a| a.name.clone())
                    .or_else(|| p.doc.as_ref().map(|d| format!("doc:{}", d.doc.name)))
            })
            .collect()
    }
    fn name(n: &str) -> Option<String> {
        Some(n.to_string())
    }
    #[test]
    fn a_new_cell_is_empty_and_an_agent_is_never_shown_twice() {
        let mut app = app_with(&["a", "b", "c", "d", "e"]);
        app.open_agent(&a_id("a"));
        assert_eq!(in_cells(&app), [name("a")], "the empty cell takes it");
        app.split(Dir::Right);
        assert_eq!(in_cells(&app), [name("a"), None]);
        assert_eq!(app.tree().focus, 1, "the new cell has the focus");
        app.open_agent(&a_id("b"));
        assert_eq!(
            in_cells(&app),
            [name("a"), name("b")],
            "the empty focused cell"
        );
        // Asking for one that is shown focuses its cell instead of showing it again.
        app.open_agent(&a_id("a"));
        assert_eq!(
            (in_cells(&app), app.tree().focus),
            ([name("a"), name("b")].to_vec(), 0)
        );
        // The cell in use is never replaced: the next one gets a cell of its own.
        app.open_agent(&a_id("c"));
        let cells = in_cells(&app);
        assert!(cells.contains(&name("a")) && cells.contains(&name("c")) && cells.len() == 3);
        assert_eq!(app.current().map(|a| a.name.as_str()), Some("c"));
        app.open_agent(&a_id("d"));
        assert_eq!(in_cells(&app).len(), 4);
        // A fifth does not fit: it gets a tab.
        app.open_agent(&a_id("e"));
        assert_eq!(in_cells(&app), [name("e")]);
        assert_eq!(app.tabs().map(|t| t.list.len()), Some(2));
        // An agent that is not listed is not opened.
        app.open_agent(&a_id("nobody"));
        assert_eq!(in_cells(&app), [name("e")]);
    }
    #[test]
    fn closing_a_cell_keeps_the_agent_and_the_last_cell() {
        let mut app = app_with(&["a", "b"]);
        app.open_agent(&a_id("a"));
        app.split(Dir::Down);
        app.open_agent(&a_id("b"));
        app.close_cell();
        assert_eq!(in_cells(&app), [name("a")]);
        assert_eq!(app.agents.len(), 2, "nothing was stopped or removed");
        app.close_cell();
        assert_eq!(in_cells(&app), [name("a")]);
        assert!(app.notice.contains("last"), "{}", app.notice);
    }
    #[test]
    fn each_project_keeps_its_own_tabs_and_opening_an_agent_goes_where_it_is() {
        let mut app = app_with(&["a", "b"]);
        app.agents[1].project = "q".into();
        app.open_agent(&a_id("a"));
        assert_eq!(app.current().map(|a| a.name.as_str()), Some("a"));
        // An agent of another project: its project is shown, with that project's tabs.
        app.open_agent(&a_id("b"));
        assert_eq!(app.project, Some(Id::new("", "q")));
        assert_eq!(in_cells(&app), [name("b")]);
        app.set_project(Some(Id::new("", "p")));
        app.split(Dir::Right);
        app.set_project(Some(Id::new("", "q")));
        assert_eq!(app.tree().len(), 1);
        app.set_project(Some(Id::new("", "p")));
        assert_eq!(app.tree().len(), 2, "p's two cells came back");
        app.open_agent(&a_id("b"));
        assert_eq!(app.project, Some(Id::new("", "q")), "b is shown there");
        app.set_project(Some(Id::new("", "p")));
        assert_eq!(app.tree().len(), 2, "p's cells are still there");
        // "Show in this cell": into the focused cell, the project on screen stays.
        app.show_here(&a_id("b"));
        assert_eq!(app.project, Some(Id::new("", "p")));
        assert_eq!(in_cells(&app), [name("a"), name("b")]);
        // "Show beside": a new cell right of the focused one.
        app.agents.push(agent_on("", "c", "idle"));
        app.agents.last_mut().unwrap().project = "r".into();
        app.show_beside(&a_id("c"));
        assert_eq!(app.project, Some(Id::new("", "p")));
        assert_eq!(in_cells(&app), [name("a"), name("b"), name("c")]);
    }
    #[test]
    fn the_tabs_of_a_project_round_trip_through_the_view_file() {
        let mut app = app_with(&["a", "b", "c"]);
        app.open_agent(&a_id("a"));
        app.split(Dir::Right);
        app.open_agent(&a_id("b"));
        app.split(Dir::Down);
        app.open_agent(&Id::new("", "c"));
        app.resize_cell(Side::Up);
        app.focus_index(1);
        let t = app.tabs.get_mut(&Id::new("", "p")).unwrap();
        t.list[0].pinned = true;
        t.list[0].name = "work".into();
        t.placed.insert("a".into());
        let saved = app.tabs_json();
        assert_eq!(saved.len(), 1);
        assert_eq!(
            (saved[0]["project"].as_str(), saved[0]["machine"].as_str()),
            (Some("p"), Some(""))
        );
        // Through text, as the file holds it, into a fresh app.
        let text = serde_json::to_string(&saved).expect("json");
        let again: Vec<Value> = serde_json::from_str(&text).expect("parse");
        let mut fresh = app_with(&[]);
        let tabs = fresh
            .tabs_from_json(&again[0], &HashMap::new())
            .expect("tabs");
        assert_eq!(
            (
                tabs.list[0].name.as_str(),
                tabs.list[0].pinned,
                tabs.settled
            ),
            ("work", true, true)
        );
        assert!(tabs.placed.contains("a"));
        fresh.tabs.insert(Id::new("", "q"), tabs);
        fresh.set_project(Some(Id::new("", "q")));
        assert_eq!(in_cells(&fresh), [name("a"), name("b"), name("c")]);
        assert_eq!(fresh.tree().focus, 1);
        assert_eq!(
            fresh.tree().geometry(app.term),
            app.tree().geometry(app.term)
        );
        // A cell that held an agent of another computer keeps its computer.
        let remote = json!({"focus": 0, "tree": {"split": "right", "ratio": 500,
            "a": {"machine": "rm", "agent": "x"}, "b": {"machine": "", "agent": "x"}}});
        let mut app = app_with(&[]);
        let tree = app
            .tree_from_json(
                &remote,
                &mut HashSet::new(),
                &HashMap::new(),
                &HashMap::new(),
            )
            .expect("a tree");
        let ids: Vec<Option<Id>> = tree
            .leaves()
            .iter()
            .map(|id| app.panes[*id].agent.clone())
            .collect();
        assert_eq!(
            ids,
            [Some(Id::new("rm", "x")), Some(Id::new("", "x"))],
            "same name, two computers, two agents"
        );
        // The same agent twice is kept in the first cell only.
        let twice = json!({"focus": 0, "tree": {"split": "down", "ratio": 500,
            "a": {"machine": "", "agent": "x"}, "b": {"machine": "", "agent": "x"}}});
        let tree = app
            .tree_from_json(
                &twice,
                &mut HashSet::new(),
                &HashMap::new(),
                &HashMap::new(),
            )
            .expect("a tree");
        let ids: Vec<Option<Id>> = tree
            .leaves()
            .iter()
            .map(|id| app.panes[*id].agent.clone())
            .collect();
        assert_eq!(ids, [Some(Id::new("", "x"))], "the second cell goes");
        // An empty cell and a damaged tree.
        assert!(
            app.tree_from_json(
                &json!({"tree": {"split": "up"}}),
                &mut HashSet::new(),
                &HashMap::new(),
                &HashMap::new()
            )
            .is_none()
        );
        let empty = json!({"tree": {"split": "right", "a": {}, "b": {}}});
        let tree = app
            .tree_from_json(
                &empty,
                &mut HashSet::new(),
                &HashMap::new(),
                &HashMap::new(),
            )
            .expect("a tree");
        assert!(
            tree.leaves()
                .iter()
                .all(|id| app.panes[*id].agent.is_none())
        );
        // A file with no tabs, or only damaged ones, gives nothing.
        assert!(
            app.tabs_from_json(&json!({"tabs": []}), &HashMap::new())
                .is_none()
        );
        assert!(
            app.tabs_from_json(
                &json!({"tabs": [{"tree": {"split": "up"}}]}),
                &HashMap::new()
            )
            .is_none()
        );
    }
    fn tab_names(app: &App) -> Vec<String> {
        app.tabs()
            .unwrap()
            .list
            .iter()
            .map(|t| t.name.clone())
            .collect()
    }
    /// The agents in the cells of tab `t`, sorted.
    fn tab_agents(app: &App, t: usize) -> Vec<String> {
        let mut v: Vec<String> = app.tabs().unwrap().list[t]
            .tree
            .leaves()
            .iter()
            .filter_map(|c| Some(app.panes[*c].agent.as_ref()?.name.clone()))
            .collect();
        v.sort();
        v
    }
    fn p() -> Id {
        Id::new("", "p")
    }
    #[test]
    fn agents_are_placed_by_role_and_workers_go_four_to_a_tab() {
        let mut app = app_with(&["w1", "w2", "w3", "w4", "w5", "p-bash1", "p-main"]);
        app.settle_tabs(&p());
        assert_eq!(tab_names(&app), ["main", "workers 1", "workers 2"]);
        assert_eq!(
            tab_agents(&app, 0),
            ["p-bash1", "p-main"],
            "the main's tab: main and shell"
        );
        assert_eq!(tab_agents(&app, 1), ["w1", "w2", "w3", "w4"]);
        assert_eq!(
            tab_agents(&app, 2),
            ["w5"],
            "the fifth worker starts a second tab"
        );
        // A closed worker frees its slot, and an empty workers tab goes.
        app.agents.retain(|a| a.name != "w5" && a.name != "w2");
        app.prune("");
        assert_eq!(tab_names(&app), ["main", "workers 1"]);
        assert_eq!(tab_agents(&app, 1), ["w1", "w3", "w4"]);
        // The next worker takes the freed slot.
        app.agents.push(agent("w6", "idle"));
        app.settle_tabs(&p());
        assert_eq!(tab_agents(&app, 1), ["w1", "w3", "w4", "w6"]);
        // One the person closed is not put back by a later list.
        let cell = app.cell_of(&a_id("w3")).unwrap().2;
        app.goto_cell(cell);
        app.close_cell();
        app.settle_tabs(&p());
        assert!(app.cell_of(&a_id("w3")).is_none());
        // A main that comes later gets the first tab, in front of the others.
        let mut app = app_with(&["w1"]);
        app.settle_tabs(&p());
        assert_eq!(tab_names(&app), ["workers 1"], "the empty cell was taken");
        app.agents.push(agent("p-main", "idle"));
        app.settle_tabs(&p());
        assert_eq!(tab_names(&app), ["main", "workers 1"]);
    }
    #[test]
    fn a_stopped_session_frees_its_cell_but_the_main_the_cell_in_use_and_named_tabs_keep_theirs() {
        let mut app = app_with(&["w1", "w2", "w3", "w4", "w5", "p-main"]);
        app.settle_tabs(&p());
        assert_eq!(tab_names(&app), ["main", "workers 1", "workers 2"]);
        let set = |app: &mut App, names: &[&str], status: &str| {
            for a in app
                .agents
                .iter_mut()
                .filter(|a| names.contains(&a.name.as_str()))
            {
                a.status = status.into();
            }
        };
        // What the app does on its lists, the second one after the wait.
        let later = |app: &mut App| {
            app.release_stopped("");
            for t in app.stopped_since.values_mut() {
                *t = Instant::now() - Duration::from_secs(60);
            }
            app.release_stopped("");
        };
        // Not at once: a restart passes through stopped and keeps its place.
        set(&mut app, &["w5", "w2", "p-main"], "stopped");
        app.release_stopped("");
        assert_eq!(tab_names(&app), ["main", "workers 1", "workers 2"]);
        later(&mut app);
        assert_eq!(
            tab_names(&app),
            ["main", "workers 1"],
            "an empty workers tab goes"
        );
        assert_eq!(tab_agents(&app, 1), ["w1", "w3", "w4"]);
        assert_eq!(
            tab_agents(&app, 0),
            ["p-main"],
            "the main keeps its cell, with Start"
        );
        // Running again, it is placed by role; a stopped one that appears gets no cell.
        set(&mut app, &["w2"], "idle");
        app.agents.push(agent("w9", "stopped"));
        app.release_stopped("");
        app.settle_tabs(&p());
        assert_eq!(tab_agents(&app, 1), ["w1", "w2", "w3", "w4"]);
        assert!(app.cell_of(&a_id("w9")).is_none());
        // The cell in use stays until the person leaves it.
        let cell = app.cell_of(&a_id("w3")).unwrap().2;
        app.goto_cell(cell);
        set(&mut app, &["w3"], "stopped");
        later(&mut app);
        assert!(app.cell_of(&a_id("w3")).is_some());
        let main = app.cell_of(&a_id("p-main")).unwrap().2;
        app.goto_cell(main);
        app.release_stopped("");
        assert!(app.cell_of(&a_id("w3")).is_none());
        // A pinned tab, and a tab the person named, keep theirs.
        app.tabs.get_mut(&p()).unwrap().list[1].pinned = true;
        set(&mut app, &["w1"], "stopped");
        later(&mut app);
        assert!(app.cell_of(&a_id("w1")).is_some());
        let tab = &mut app.tabs.get_mut(&p()).unwrap().list[1];
        (tab.pinned, tab.name) = (false, "review".into());
        app.release_stopped("");
        assert!(app.cell_of(&a_id("w1")).is_some());
    }
    #[test]
    fn the_sidebar_folds_stopped_sessions_and_lists_each_sessions_newest_document_if_unread() {
        let mut app = app_with(&["p-main", "w1", "w2", "w3"]);
        app.machines[0].projects = vec![("p".into(), "/p".into())];
        for a in app.agents.iter_mut().filter(|a| a.name != "w1") {
            a.status = "stopped".into();
        }
        let agents = |app: &App| -> Vec<String> {
            app.side_rows()
                .iter()
                .filter_map(|r| match r {
                    SideRow::Agent(a) => Some(a.name.clone()),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(agents(&app), ["p-main", "w1"], "the main is always listed");
        assert!(app.side_rows().contains(&SideRow::Stopped(p(), 2)));
        app.toggle_stopped(&p());
        assert_eq!(agents(&app), ["p-main", "w1", "w2", "w3"]);
        // A newer read document keeps w1's older unread ones hidden; none older than a day.
        let now = crate::now();
        let doc = |id: &str, by: &str, new: bool, ago: u64| json!({"id": id, "project": "p", "title": id, "by": by, "new": new, "shown": now - ago});
        app.docs = docs::parse(
            "",
            &json!({"docs": [doc("a", "w1", true, 600), doc("b", "w1", true, 60), doc("c", "w2", true, 90_000),
                doc("d", "w2", true, 30), doc("e", "w1", false, 10)]}),
        );
        let listed: Vec<String> = app
            .side_rows()
            .iter()
            .filter_map(|r| match r {
                SideRow::Doc(d) => Some(d.name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(listed, ["d"]);
        // Shown in the same second: the later record is the newer, whatever the ids.
        app.docs = docs::parse(
            "",
            &json!({"docs": [doc("z", "w1", true, 5), doc("y", "w1", true, 5)]}),
        );
        assert!(unread_in_sidebar(1, &app.docs, now) && !unread_in_sidebar(0, &app.docs, now));
        app.docs[1].new = false;
        assert!(!unread_in_sidebar(0, &app.docs, now));
    }
    #[test]
    fn a_shell_the_person_makes_goes_where_the_person_is_not_by_role() {
        // + shell: the cell made for the person, filled when the shell is listed (`new_shell`).
        let make = |app: &mut App, name: &str| {
            app.agents.push(agent(name, "idle"));
            let cell = app.cell_for_person(&p());
            app.goto_cell(cell);
            app.terminal_opened(&p(), name, Some(cell));
        };
        // Into the empty cell, and the tab keeps its name.
        let mut app = app_with(&[]);
        app.settle_tabs(&p());
        make(&mut app, "w1");
        assert_eq!(tab_names(&app), ["main"]);
        assert_eq!(in_cells(&app), [name("w1")]);
        // Beside the focused cell, not in a workers tab.
        make(&mut app, "w2");
        assert_eq!(tab_names(&app), ["main"]);
        assert_eq!(tab_agents(&app, 0), ["w1", "w2"]);
        let cell = app.cell_of(&a_id("w2")).unwrap().2;
        assert_eq!(app.focused(), cell, "the person goes to it");
        // The tab holds four: one new tab, and the status line says so.
        for w in ["w3", "w4", "w5"] {
            make(&mut app, w);
        }
        assert_eq!(tab_names(&app), ["main", "tab 1"]);
        assert_eq!(tab_agents(&app, 0), ["w1", "w2", "w3", "w4"]);
        assert_eq!(tab_agents(&app, 1), ["w5"]);
        assert!(app.notice.contains("opened tab 1"), "{}", app.notice);
    }
    #[test]
    fn an_agent_started_by_an_agent_still_goes_to_a_workers_tab() {
        let mut app = app_with(&["p-main"]);
        app.settle_tabs(&p());
        app.agents.push(agent("w1", "idle"));
        app.place_new(&p());
        assert_eq!(tab_names(&app), ["main", "workers 1"]);
        assert_eq!(tab_agents(&app, 1), ["w1"]);
    }
    fn set_main(app: &mut App, name: &str) {
        for a in &mut app.agents {
            a.main = Some(a.name == name);
        }
    }
    fn arrange(app: &mut App) {
        app.arrange_main(&p());
    }
    #[test]
    fn a_main_set_later_moves_to_the_main_tab_and_the_workers_stay_in_theirs() {
        let mut app = app_with(&["w1", "w2", "boss"]);
        set_main(&mut app, "none");
        app.settle_tabs(&p());
        assert_eq!(tab_names(&app), ["workers 1"]);
        set_main(&mut app, "boss");
        app.arrange_main(&p());
        assert_eq!(tab_names(&app), ["main", "workers 1"]);
        assert_eq!(tab_agents(&app, 0), ["boss"]);
        assert_eq!(tab_agents(&app, 1), ["w1", "w2"]);
        assert!(app.notice.contains("boss is now main"), "{}", app.notice);
        // Once: another look changes and says nothing.
        app.notice.clear();
        let before = app.layout_doc(&p());
        arrange(&mut app);
        assert_eq!((app.layout_doc(&p()), app.notice.as_str()), (before, ""));
    }
    #[test]
    fn a_main_alone_in_its_tab_brings_the_tab_not_the_cell() {
        let mut app = app_with(&["w1", "w2", "w3", "w4", "boss"]);
        set_main(&mut app, "none");
        app.settle_tabs(&p());
        assert_eq!(tab_names(&app), ["workers 1", "workers 2"]);
        let (tab, cell) = {
            let t = &app.tabs().unwrap().list[1];
            (t.id.clone(), *t.tree.focused())
        };
        set_main(&mut app, "boss");
        arrange(&mut app);
        assert_eq!(tab_names(&app), ["main", "workers 1"]);
        let first = &app.tabs().unwrap().list[0];
        assert_eq!((&first.id, first.tree.leaves()), (&tab, vec![&cell]));
    }
    #[test]
    fn a_new_main_is_alone_and_other_cells_keep_their_focus_and_identity() {
        let mut app = app_with(&["old", "new", "w1", "p-bash1"]);
        set_main(&mut app, "old");
        app.settle_tabs(&p());
        let old = app.cell_of(&a_id("old")).unwrap().2;
        let shell = app.cell_of(&a_id("p-bash1")).unwrap().2;
        let worker = app.cell_of(&a_id("w1")).unwrap().2;
        app.goto_cell(worker);
        set_main(&mut app, "new");
        app.settle_tabs(&p());
        assert_eq!(tab_names(&app)[0], "main");
        assert_eq!(tab_agents(&app, 0), ["new"]);
        assert_eq!(app.focused(), worker);
        assert_eq!(app.cell_of(&a_id("old")).unwrap().2, old);
        assert_eq!(app.cell_of(&a_id("p-bash1")).unwrap().2, shell);
        let before = app.layout_doc(&p());
        app.settle_tabs(&p());
        assert_eq!(app.layout_doc(&p()), before, "settled once");
    }
    #[test]
    fn assigning_a_main_moves_it_from_a_pinned_tab_and_keeps_the_keyboard_in_its_cell() {
        let mut app = app_with(&["w1", "boss"]);
        set_main(&mut app, "none");
        app.settle_tabs(&p());
        app.toggle_pin(0);
        let boss = app.cell_of(&a_id("boss")).unwrap().2;
        app.goto_cell(boss);
        set_main(&mut app, "boss");
        app.settle_tabs(&p());
        assert_eq!(tab_names(&app), ["main", "workers 1"]);
        assert_eq!(tab_agents(&app, 0), ["boss"]);
        assert_eq!(app.focused(), boss);
        assert!(app.tabs().unwrap().list[1].pinned);
    }
    #[test]
    fn a_layout_arranged_for_the_current_main_is_taken_as_it_is() {
        let mut one = app_with(&["w1", "w2", "boss"]);
        set_main(&mut one, "none");
        one.settle_tabs(&p());
        set_main(&mut one, "boss");
        arrange(&mut one);
        let doc = one.layout_doc(&p()).unwrap();
        // Another device had the same tabs before the change; the main is set and the document arrives.
        let mut two = app_with(&["w1", "w2", "boss"]);
        set_main(&mut two, "none");
        two.settle_tabs(&p());
        set_main(&mut two, "boss");
        two.arrange_main(&p());
        two.adopt_layout(&p(), &doc);
        two.notice.clear();
        arrange(&mut two);
        assert_eq!(tab_names(&two), ["main", "workers 1"]);
        assert_eq!(tab_agents(&two, 0), ["boss"]);
        assert_eq!(two.notice, "", "it did not arrange again");
    }
    #[test]
    fn an_agent_moves_a_worker_beside_or_away_but_never_the_focused_cell_or_a_pinned_tab() {
        let mut app = app_with(&["p-main", "w1", "w2", "w3", "w4"]);
        app.settle_tabs(&p());
        let main = a_id("p-main");
        // The person is in the main's cell.
        app.goto_cell(app.cell_of(&main).unwrap().2);
        let line = app.place_worker(&main, &a_id("w1"), Way::Beside).unwrap();
        assert_eq!(line, "placed w1 beside p-main");
        assert_eq!(tab_agents(&app, 0), ["p-main", "w1"]);
        assert_eq!(
            app.focused(),
            app.cell_of(&main).unwrap().2,
            "the keyboard did not move"
        );
        for w in ["w2", "w3"] {
            app.place_worker(&main, &a_id(w), Way::Beside).unwrap();
        }
        assert_eq!(tab_agents(&app, 0), ["p-main", "w1", "w2", "w3"]);
        // The tab is full: the worker placed longest ago goes to a workers tab, not the focus.
        app.place_worker(&main, &a_id("w4"), Way::Beside).unwrap();
        assert_eq!(tab_agents(&app, 0), ["p-main", "w2", "w3", "w4"]);
        assert!(app.tabs().unwrap().list[1].name.starts_with("workers"));
        assert_eq!(tab_agents(&app, 1), ["w1"]);
        // Away: back to a workers tab; one already there stays.
        let line = app.place_worker(&main, &a_id("w2"), Way::Away).unwrap();
        assert_eq!(line, "moved w2 to workers 1");
        assert_eq!(tab_agents(&app, 1), ["w1", "w2"]);
        assert!(
            app.place_worker(&main, &a_id("w2"), Way::Away)
                .unwrap()
                .contains("already")
        );
        // The cell being used is never moved, even when a worker has it.
        let w3 = app.cell_of(&a_id("w3")).unwrap().2;
        app.goto_cell(w3);
        let before = (tab_agents(&app, 0), tab_agents(&app, 1));
        let err = app.place_worker(&main, &a_id("w3"), Way::Away).unwrap_err();
        assert!(err.contains("being used"), "{err}");
        assert_eq!((tab_agents(&app, 0), tab_agents(&app, 1)), before);
        // A pinned tab is never changed: not to add, not to take from.
        app.goto_cell(app.cell_of(&main).unwrap().2);
        app.toggle_pin(0);
        assert!(
            app.place_worker(&main, &a_id("w1"), Way::Beside)
                .unwrap_err()
                .contains("pinned")
        );
        assert!(
            app.place_worker(&main, &a_id("w3"), Way::Away)
                .unwrap_err()
                .contains("pinned")
        );
        assert_eq!(tab_agents(&app, 0), ["p-main", "w3", "w4"]);
        // Another project's session, a stranger, and a main that is on no cell.
        app.agents.push(Agent {
            project: "q".into(),
            ..agent("x", "idle")
        });
        assert!(
            app.place_worker(&main, &a_id("x"), Way::Beside)
                .unwrap_err()
                .contains("another project")
        );
        assert!(
            app.place_worker(&main, &a_id("nobody"), Way::Beside)
                .is_err()
        );
    }
    #[test]
    fn a_pinned_or_full_tab_is_not_changed_when_a_worker_starts() {
        let mut app = app_with(&["w1"]);
        app.settle_tabs(&p());
        app.toggle_pin(0);
        app.agents.push(agent("w2", "idle"));
        app.settle_tabs(&p());
        assert_eq!(
            tab_agents(&app, 0),
            ["w1"],
            "the pinned workers tab is as it was"
        );
        assert_eq!(tab_names(&app), ["workers 1", "workers 2"]);
        assert_eq!(tab_agents(&app, 1), ["w2"]);
    }
    #[test]
    fn an_earlier_file_keeps_the_layout_the_person_made_and_the_rest_is_placed_by_role() {
        // Every agent was a tab, one selected; some had a layout of several cells.
        let mut app = app_with(&["a", "b", "c", "d", "e"]);
        app.tabs.clear();
        let layout = json!({"focus": 1, "tree": {"split": "right", "ratio": 500,
            "a": {"machine": "", "agent": "b"}, "b": {"machine": "", "agent": "c"}}});
        let tree = app
            .tree_from_json(
                &layout,
                &mut HashSet::new(),
                &HashMap::new(),
                &HashMap::new(),
            )
            .unwrap();
        app.legacy.insert(p(), (Some("d".into()), Some(tree)));
        app.project = None;
        app.set_project(Some(p()));
        assert_eq!(
            tab_names(&app),
            ["b", "workers 1"],
            "the layout stays one tab; no tab per agent"
        );
        assert_eq!(tab_agents(&app, 0), ["b", "c"]);
        assert_eq!(
            tab_agents(&app, 1),
            ["a", "d", "e"],
            "the others are placed as on a fresh start"
        );
        assert_eq!(
            app.tabs().unwrap().active,
            1,
            "the tab that held the selected agent"
        );
        // A main among them takes the first tab, workers the workers tabs.
        let mut app = app_with(&["w1", "w2", "p-main"]);
        app.tabs.clear();
        app.legacy.insert(p(), (Some("w2".into()), None));
        app.project = None;
        app.set_project(Some(p()));
        assert_eq!(tab_names(&app), ["main", "workers 1"]);
        assert_eq!(tab_agents(&app, 1), ["w1", "w2"]);
        assert_eq!(app.tabs().unwrap().active, 1);
        // A project the old file knew nothing of is placed by role.
        let mut app = app_with(&["a", "b"]);
        app.tabs.clear();
        app.project = None;
        app.set_project(Some(p()));
        assert_eq!(tab_names(&app), ["workers 1"]);
    }
    #[test]
    fn the_view_file_is_written_when_the_layout_changes_not_only_on_leave() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("app-view.json");
        let mut app = app_with(&["a", "b"]);
        app.settle_tabs(&p());
        app.view_checked = Instant::now() - Duration::from_secs(2);
        app.save_view(&file, false);
        let first = std::fs::read_to_string(&file).expect("written without leaving");
        // Looked at again within a second: nothing is read or written.
        app.toggle_pin(0);
        app.view_checked = Instant::now();
        app.save_view(&file, false);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), first, "coalesced");
        // Periodic saves may coalesce while a registry operation owns the shared lock.
        // Observe the durable pin, not an assumption that this one nonblocking attempt won.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            app.view_checked = Instant::now() - Duration::from_secs(2);
            app.save_view(&file, false);
            let v: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
            if v["projects"][0]["tabs"][0]["pinned"] == true {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the periodic pin save never committed"
            );
            thread::sleep(Duration::from_millis(10));
        }
        // Not before this computer's first list.
        let mut fresh = app_with(&[]);
        fresh.machines[0].loaded = false;
        fresh.view_checked = Instant::now() - Duration::from_secs(2);
        let other = d.path().join("other.json");
        fresh.save_view(&other, false);
        assert!(!other.exists());
        fresh.save_view(&other, true);
        assert!(other.exists(), "leaving always writes");
    }
    #[test]
    fn another_devices_arrangement_is_applied_keeping_the_screen_the_tab_and_the_focus() {
        let mut one = app_with(&["a", "b", "c"]);
        one.settle_tabs(&p());
        let b = one.cell_of(&a_id("b")).unwrap().2;
        one.goto_cell(b);
        let doc = one.layout_doc(&p()).unwrap();
        // A second device starts from the same document, then closes the cell of c and pins the tab.
        let mut two = app_with(&["a", "b", "c"]);
        assert!(two.adopt_layout(&p(), &doc));
        assert_eq!(tab_agents(&two, 0), ["a", "b", "c"]);
        let c = two.cell_of(&a_id("c")).unwrap().2;
        two.goto_cell(c);
        two.close_cell();
        two.toggle_pin(0);
        let doc2 = two.layout_doc(&p()).unwrap();
        // The first applies it: c is gone, the tab is pinned, the cells that stay keep their pane
        // (its screen) and the keyboard stays in b's cell.
        let (pane_a, pane_b) = (one.cell_of(&a_id("a")).unwrap().2, b);
        assert!(one.adopt_layout(&p(), &doc2));
        assert_eq!(tab_agents(&one, 0), ["a", "b"]);
        assert!(one.tabs().unwrap().list[0].pinned);
        assert_eq!(one.cell_of(&a_id("a")).unwrap().2, pane_a);
        assert_eq!(one.cell_of(&a_id("b")).unwrap().2, pane_b);
        assert_eq!(one.focused(), pane_b, "the person's cell did not change");
        assert!(one.cell_of(&a_id("c")).is_none());
        // The same document again changes nothing.
        assert!(!one.adopt_layout(&p(), &doc2));
        // The document carries no keyboard focus and no tab on screen.
        assert!(doc2["tabs"][0].get("focus").is_none() && doc2.get("active").is_none());
    }
    #[test]
    fn adopting_a_move_follows_the_cell_only_for_a_new_main_assignment() {
        for main_changed in [false, true] {
            let mut app = app_with(&["a", "b", "c"]);
            app.settle_tabs(&p());
            let b = app.cell_of(&a_id("b")).unwrap().2;
            let c = app.cell_of(&a_id("c")).unwrap().2;
            let tabs = app.tabs.get_mut(&p()).unwrap();
            tabs.remove_cell(b);
            tabs.remove_cell(c);
            tabs.insert_tab(1, "notes", b);
            tabs.add_cell(1, c, app.term);
            app.goto_cell(b);
            let mut doc = app.layout_doc(&p()).unwrap();
            let a_leaf = doc["tabs"][0]["tree"].clone();
            let b_leaf = doc["tabs"][1]["tree"]["a"].clone();
            let c_leaf = doc["tabs"][1]["tree"]["b"].clone();
            doc["tabs"][0]["tree"] =
                json!({"split": "right", "ratio": 500, "a": a_leaf, "b": b_leaf});
            doc["tabs"][1]["tree"] = c_leaf;
            if main_changed {
                doc["main"] = json!("new-main");
            }
            app.adopt_layout(&p(), &doc);
            assert_eq!(app.tabs().unwrap().active, usize::from(!main_changed));
            assert_eq!(app.focused(), if main_changed { b } else { c });
        }
    }
    /// An app on the computer `host`, which holds `other` (label, host) as saved machines, showing
    /// the project "p" held by `owner` ("" for itself) with these agents (machine, name).
    fn app_seeing(host: &str, other: (&str, &str), owner: &str, agents: &[(&str, &str)]) -> App {
        let mut app = App::new(ThemeName::ALL[0], Keymap::defaults());
        app.term = Rect::new(0, 1, 80, 24);
        app.machines[0].label = host.into();
        app.machines.push(Mach::for_test(other.0, other.1));
        for m in &mut app.machines {
            m.loaded = true;
        }
        let project = Id::new(owner, "p");
        app.set_project(Some(project.clone()));
        app.agents = agents.iter().map(|(m, n)| agent_on(m, n, "idle")).collect();
        app.settle_tabs(&project);
        app
    }
    fn shown(app: &App) -> Vec<Option<Id>> {
        let mut all: Vec<Option<Id>> = app
            .tabs()
            .unwrap()
            .cells()
            .iter()
            .map(|c| app.panes[c].agent.clone())
            .collect();
        all.sort_by_key(|a| a.as_ref().map(|a| a.name.clone()));
        all
    }
    #[test]
    fn two_apps_that_name_the_computers_differently_read_the_shared_document_the_same_way() {
        // The owner (host-a) holds the project; host-b's app saves host-a as "one", host-a's saves host-b as "two".
        let mut owner = app_seeing("host-a", ("two", "host-b"), "", &[("", "a"), ("", "b")]);
        let mut viewer = app_seeing(
            "host-b",
            ("one", "host-a"),
            "one",
            &[("one", "a"), ("one", "b")],
        );
        let doc = owner.layout_doc(&Id::new("", "p")).unwrap();
        let text = doc.to_string();
        assert!(
            text.contains("\"machine\":\"\"") && !text.contains("\"one\""),
            "the owner's agents are \"\", not a viewer's label: {text}"
        );
        let vp = Id::new("one", "p");
        assert!(viewer.adopt_layout(&vp, &doc));
        assert_eq!(
            shown(&viewer),
            [Some(Id::new("one", "a")), Some(Id::new("one", "b"))],
            "the owner's agents, in the viewer's ids"
        );
        // Neither app has anything to add: they write the same text.
        assert_eq!(viewer.layout_doc(&vp).unwrap(), doc);
        assert!(!owner.adopt_layout(&Id::new("", "p"), &viewer.layout_doc(&vp).unwrap()));
        assert_eq!(
            shown(&owner),
            [Some(Id::new("", "a")), Some(Id::new("", "b"))]
        );
    }
    #[test]
    fn two_saved_computers_with_one_install_id_are_said_once_and_one_computer_saved_twice_is_not() {
        let mut app = app_seeing("host-a", ("desk", "host-d"), "", &[]);
        app.machines[0].install = Some("id-a".into());
        app.machines[1].install = Some("id-x".into());
        // The same computer under a second name: one host, nothing to say.
        let mut again = Mach::for_test("desk2", "host-d");
        again.install = Some("id-x".into());
        app.machines.push(again);
        app.check_ids();
        assert!(app.notice.is_empty(), "{}", app.notice);
        // A copied state: another host with the same id.
        let mut lab = Mach::for_test("lab", "host-l");
        lab.install = Some("id-x".into());
        app.machines.push(lab);
        app.check_ids();
        assert!(
            app.notice
                .contains("have one install id: run `pctl machine id --new` on one"),
            "{}",
            app.notice
        );
        app.notice.clear();
        app.check_ids();
        assert!(app.notice.is_empty(), "once");
    }
    #[test]
    fn an_app_leaves_pruning_to_a_computer_that_arranges_its_projects() {
        let mut app = app_with(&["a", "b"]);
        app.settle_tabs(&p());
        assert!(app.cell_of(&a_id("b")).is_some());
        let doc = app.layout_doc(&p()).unwrap();
        app.shared.insert(p(), shared::Shared::at(5, &doc));
        app.arranges_here = true;
        // b leaves the list: the computer that holds the project prunes it, not this app.
        let only_a = || {
            Update::from_list(
                "",
                Ok(
                    json!({"sessions": [{"name": "a", "project": "p", "status": "idle"}],
                    "projects": [{"name": "p", "root": "/"}], "connected": true}),
                ),
            )
        };
        app.apply(only_a());
        assert!(
            app.cell_of(&a_id("b")).is_some(),
            "the app pruned beside the owner"
        );
        // An app for a computer that does not arrange still does.
        app.arranges_here = false;
        app.apply(only_a());
        assert!(app.cell_of(&a_id("b")).is_none());
    }
    #[test]
    fn the_first_automatic_snapshot_marks_cells_and_manual_edits_relinquish_them() {
        let names = ["a", "b", "c", "d", "e"];
        let mut app = app_with(&names);
        app.settle_tabs(&p());
        let managed = |app: &App| {
            app.tabs()
                .unwrap()
                .cells()
                .into_iter()
                .all(|n| app.agent_json(n)["auto_placed"] == true)
        };
        assert!(
            managed(&app),
            "the first automatic layout has no provenance"
        );
        let doc = app.layout_doc(&p()).unwrap();
        let mut loaded = app_with(&names);
        loaded.settle_tabs(&p());
        loaded.adopt_layout(&p(), &doc);
        assert!(
            managed(&loaded),
            "provenance did not survive the shared document"
        );
        app.swap_cell(true);
        assert!(
            app.tabs()
                .unwrap()
                .tab()
                .tree
                .leaves()
                .into_iter()
                .all(|n| app.agent_json(*n).get("auto_placed").is_none()),
            "a manual swap kept automatic ownership"
        );
        let legacy = json!({"tabs": [{"id":"old", "name":"workers 1", "tree":{"cell":"old-a", "machine":"", "agent":"a"}}]});
        loaded.adopt_layout(&p(), &legacy);
        assert!(!managed(&loaded), "unmarked saved layouts became automatic");
    }
    #[test]
    fn a_tidy_request_follows_an_unpublished_pin_in_the_same_owner_batch() {
        let root = tempfile::tempdir().unwrap();
        let folder = std::fs::canonicalize(root.path()).unwrap();
        let core = Core::new(folder.join("s"), "/not/tmux".into()).unwrap();
        let project = core.register_project("p", &folder).unwrap();
        let names = ["a", "b", "c", "d", "e", "f"];
        for name in names {
            core.register_agent(&project.id, name, &folder, vec!["sh".into()], "generic")
                .unwrap();
        }
        let mut app = app_with(&names);
        app.settle_tabs(&p());
        app.tabs.get_mut(&p()).unwrap().list[1].tree.swap(0, 1);
        let doc = app.layout_doc(&p()).unwrap();
        core.layout_put("p", 0, &doc, "seed").unwrap();
        app.shared.insert(p(), shared::Shared::at(1, &doc));
        app.tabs.get_mut(&p()).unwrap().list[0].pinned = true;
        let pinned = app.layout_doc(&p()).unwrap()["tabs"][0].clone();

        app.tidy_workers(&core, &p());
        let log = core.layout_since("p", 1).unwrap();
        let kinds: Vec<_> = log["ops"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["tab.pin", "workers.tidy"]);
        assert_eq!(core.layout_get("p", 0).unwrap()["doc"]["tabs"][0], pinned);
        // Consume the response and canonical document: a later diff must not undo the pin.
        for _ in 0..4 {
            app.sync_layouts(&core);
        }
        assert_eq!(app.layout_doc(&p()).unwrap()["tabs"][0], pinned);
        assert_eq!(core.layout_since("p", 1).unwrap()["ops"], log["ops"]);
    }
    #[test]
    fn a_rename_typed_in_a_box_goes_with_what_the_person_saw_when_it_opened() {
        let mut app = app_with(&["p-main", "w1"]);
        app.settle_tabs(&p());
        let doc = app.layout_doc(&p()).unwrap();
        app.shared.insert(p(), shared::Shared::at(5, &doc));
        app.rename_modal(0);
        // Another device renames the same tab while the box is open; its document comes in.
        let mut theirs = doc.clone();
        theirs["tabs"][0]["name"] = json!("theirs");
        let mut sh = app.shared.remove(&p()).unwrap();
        app.layout_answer(
            &p(),
            &mut sh,
            shared::Wait::Get,
            Ok(json!({"seq": 6, "doc": theirs})),
        );
        app.shared.insert(p(), sh);
        assert_eq!(app.ops_base(&p()), Some(6), "taken");
        if let Some(Modal::Rename { text, .. }) = &mut app.modal {
            *text = "mine".into();
        }
        app.apply_rename();
        assert_eq!(app.tabs().unwrap().list[0].name, "mine");
        assert_eq!(
            app.ops_base(&p()),
            Some(5),
            "the rename is sent as made on seq 5"
        );
    }
    #[test]
    fn the_app_whose_change_was_replaced_says_what_won_and_where_once() {
        let mut app = app_seeing("host-a", ("desk", "host-d"), "", &[]);
        app.machines[0].install = Some("id-a".into());
        app.machines[1].install = Some("id-d".into());
        let me = app.device();
        let renamed = |by: &str, overrode: &str| {
            json!({"kind": "tab.rename", "args": {"tab": "t", "name": "notes"}, "device": by,
                "result": {"outcome": "applied", "overrode": {"device": overrode}}})
        };
        // Another device's change replaced one of another app's: not ours, nothing said.
        app.say_overridden(&[renamed("id-d/x", "id-z/y")]);
        assert!(app.notice.is_empty());
        app.say_overridden(&[renamed("id-d/x", &me)]);
        assert_eq!(app.notice, "Tab renamed to notes on desk");
        // A second app on this computer, and a cell change (noise until the owner places itself).
        app.say_overridden(&[renamed("id-a/other", &me)]);
        assert_eq!(app.notice, "Tab renamed to notes on another app here");
        // Two computers without an install id (older pctl) are not "here".
        app.machines[0].install = None;
        let me = app.device();
        app.say_overridden(&[renamed("/other", &me)]);
        assert_eq!(app.notice, "Tab renamed to notes on another device");
        app.notice.clear();
        app.say_overridden(&[
            json!({"kind": "tab.set", "device": "id-d/x", "result": {"overrode": {"device": me}}}),
        ]);
        assert!(app.notice.is_empty());
    }
    #[test]
    fn an_older_app_on_the_project_is_said_once_and_named_by_its_address() {
        let mut app = app_seeing("host-a", ("desk", "host-d"), "", &[]);
        let me = app.device();
        let set =
            json!({"kind": "tab.set", "device": "old:10.0.0.5", "result": {"outcome": "applied"}});
        app.say_overridden(std::slice::from_ref(&set));
        assert_eq!(app.notice, "10.0.0.5: older pctl, read-only 2026-11-05");
        app.notice.clear();
        app.say_overridden(&[set]);
        assert!(app.notice.is_empty(), "once");
        let renamed = json!({"kind": "tab.rename", "args": {"tab": "t", "name": "notes"}, "device": "old:",
            "result": {"outcome": "applied", "overrode": {"device": me}}});
        app.say_overridden(&[renamed]);
        assert_eq!(app.notice, "Tab renamed to notes on a device");
    }
    #[test]
    fn computers_are_named_by_install_id_so_two_with_one_host_name_stay_apart() {
        // A viewer saves two computers that share a host name ("twin") as x and y.
        let mut viewer = app_seeing("host-v", ("x", "twin"), "", &[]);
        viewer.machines.push(Mach::for_test("y", "twin"));
        viewer.machines[1].install = Some("id-1".into());
        viewer.machines[2].install = Some("id-2".into());
        let p = Id::new("", "p");
        let doc = json!({"tabs": [{"id": "t", "name": "main", "pinned": false, "tree": {"split": "right", "ratio": 500,
            "a": {"cell": "c1", "agent": "w", "machine": "id-1"},
            "b": {"cell": "c2", "agent": "w", "machine": "id-2"}}}]});
        let read = viewer.read_shared(&p, doc.clone());
        let tree = &read["tabs"][0]["tree"];
        assert_eq!(
            (tree["a"]["machine"].as_str(), tree["b"]["machine"].as_str()),
            (Some("x"), Some("y"))
        );
        // Written back by id, never by the shared host name.
        assert_eq!(viewer.to_shared(&p, read), doc);
        // A document from before ids names a computer by host: still read.
        let old = json!({"tabs": [{"id": "t", "name": "main", "pinned": false,
            "tree": {"cell": "c1", "agent": "w", "machine": "host-z"}}]});
        viewer.machines[2].install = None;
        viewer.machines.push(Mach::for_test("z", "host-z"));
        let read = viewer.read_shared(&p, old);
        assert_eq!(read["tabs"][0]["tree"]["machine"], "z");
    }
    #[test]
    fn a_name_used_again_by_a_new_session_is_placed_though_the_old_one_was_closed() {
        let mut app = app_with(&["p-main", "w1"]);
        app.settle_tabs(&p());
        let cell = app.cell_of(&a_id("w1")).unwrap().2;
        app.goto_cell(cell);
        app.close_cell();
        app.settle_tabs(&p());
        assert!(app.cell_of(&a_id("w1")).is_none(), "closed by the person");
        // The ids go with the shared document.
        app.forget_reused_names("");
        let doc = app.layout_doc(&p()).unwrap();
        assert_eq!(doc["agent_ids"]["w1"], "id-w1", "{doc}");
        // Closed, then added again under the same name while no app listed: a new registration.
        app.agents.retain(|a| a.name != "w1");
        app.agents.push(Agent {
            agent_id: "id-w1-again".into(),
            ..agent("w1", "idle")
        });
        app.forget_reused_names("");
        app.settle_tabs(&p());
        assert!(
            app.cell_of(&a_id("w1")).is_some(),
            "the new w1 gets a place"
        );
        // The same registration listed again stays closed.
        let cell = app.cell_of(&a_id("w1")).unwrap().2;
        app.goto_cell(cell);
        app.close_cell();
        app.forget_reused_names("");
        app.settle_tabs(&p());
        assert!(app.cell_of(&a_id("w1")).is_none());
    }
    /// The shared layout of a live project after two apps repaired a document that held every
    /// worker twice: the main's tab, a document, five workers tabs with one empty cell each, and
    /// every agent in `placed`.
    fn emptied_layout() -> (Value, Vec<String>) {
        let names: Vec<String> = ["proj-main", "proj-mate"]
            .into_iter()
            .map(String::from)
            .chain((1..=9).map(|n| format!("w{n}")))
            .collect();
        let empty = |id: &str, name: &str| json!({"id": id, "name": name, "pinned": false, "tree": {"cell": format!("c-{id}")}});
        let doc = json!({"tabs": [
            {"id": "t-main", "name": "main", "pinned": false, "tree": {"split": "down", "ratio": 500,
                "a": {"cell": "c-main", "agent": "proj-main", "machine": ""},
                "b": {"cell": "c-mate", "agent": "proj-mate", "machine": ""}}},
            {"id": "t-doc", "name": "Review notes", "pinned": false, "tree": {"cell": "c-doc", "doc": {"id": "d1", "machine": ""}}},
            empty("t4", "workers 4"), empty("t1", "workers 1"), empty("t2", "workers 2"),
            empty("t3", "workers 3"), empty("t5", "workers 5")],
            "placed": names, "applied_places": 0, "opens": {"/d1": 1, "own/d1": 1}, "main": null});
        (doc, names)
    }
    fn age_lost(app: &mut App) {
        for since in app.lost_seen.values_mut() {
            *since = Instant::now() - Duration::from_secs(30);
        }
    }
    fn cells_by_tab(app: &App) -> Vec<(String, Vec<Option<String>>)> {
        app.tabs()
            .unwrap()
            .list
            .iter()
            .map(|t| {
                let agents = t
                    .tree
                    .leaves()
                    .iter()
                    .map(|c| app.panes[*c].agent.as_ref().map(|a| a.name.clone()))
                    .collect();
                (t.name.clone(), agents)
            })
            .collect()
    }
    #[test]
    fn a_layout_left_with_empty_workers_tabs_loses_them_and_the_agents_come_back_by_role() {
        let (doc, names) = emptied_layout();
        let agents: Vec<(&str, &str)> = names.iter().map(|n| ("", n.as_str())).collect();
        let mut app = app_seeing("host-a", ("two", "host-b"), "", &agents);
        let p = Id::new("", "p");
        assert!(app.adopt_layout(&p, &doc));
        assert!(
            cells_by_tab(&app)
                .iter()
                .filter(|(_, a)| a == &[None])
                .count()
                >= 5,
            "the empty cells are what the document has"
        );
        app.settle_tabs(&p);
        assert!(
            !cells_by_tab(&app)
                .iter()
                .any(|(n, a)| n.starts_with("workers") && a.iter().all(Option::is_none)),
            "no empty workers tab is left: {:?}",
            cells_by_tab(&app)
        );
        // Nothing is placed before the wait is over; then every worker is in one cell.
        age_lost(&mut app);
        app.settle_tabs(&p);
        let shown: Vec<String> = cells_by_tab(&app)
            .into_iter()
            .flat_map(|(_, a)| a)
            .flatten()
            .collect();
        let mut sorted = shown.clone();
        sorted.sort();
        let mut want = names.clone();
        want.sort();
        assert_eq!(sorted, want, "each agent once: {:?}", cells_by_tab(&app));
        assert!(
            cells_by_tab(&app)
                .iter()
                .filter(|(n, _)| n.starts_with("workers"))
                .all(|(_, a)| a.iter().all(Option::is_some)),
            "no empty cell: {:?}",
            cells_by_tab(&app)
        );
        let tab_names: Vec<String> = cells_by_tab(&app).into_iter().map(|(n, _)| n).collect();
        let mut unique = tab_names.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), tab_names.len(), "tab names are distinct");
    }
    #[test]
    fn an_agent_whose_cell_the_person_closed_is_not_placed_again() {
        let mut app = app_with(&["a", "b", "c"]);
        app.settle_tabs(&p());
        let cell = app.cell_of(&a_id("b")).unwrap().2;
        app.close_pane(cell);
        assert!(app.tabs().unwrap().closed.contains("b"));
        age_lost(&mut app);
        app.settle_tabs(&p());
        app.lost_seen.clear();
        age_lost(&mut app);
        app.settle_tabs(&p());
        assert!(app.cell_of(&a_id("b")).is_none(), "b stays closed");
        // The shared document carries it, so another device does not put b back either.
        let doc = app.layout_doc(&p()).unwrap();
        assert_eq!(doc["closed"], json!(["b"]));
        // An agent a document took out of its cell is placed again.
        let mut doc = app.layout_doc(&p()).unwrap();
        let c = app.cell_of(&a_id("c")).unwrap().2;
        let cid = app.panes[&c].cid.clone();
        let mut gone = false;
        for t in doc["tabs"].as_array_mut().unwrap() {
            let text = t["tree"].to_string();
            if text.contains(&cid) {
                t["tree"] =
                    serde_json::from_str(&text.replace("\"agent\":\"c\"", "\"x\":0")).unwrap();
                gone = true;
            }
        }
        assert!(gone);
        app.adopt_layout(&p(), &doc);
        assert!(app.cell_of(&a_id("c")).is_none());
        app.settle_tabs(&p());
        age_lost(&mut app);
        app.settle_tabs(&p());
        assert!(app.cell_of(&a_id("c")).is_some(), "c is back");
        // One the person replaced by another agent in its cell stays out.
        let a = app.cell_of(&a_id("a")).unwrap().2;
        app.panes.get_mut(&a).unwrap().agent = Some(a_id("c"));
        app.settle_tabs(&p());
        age_lost(&mut app);
        app.settle_tabs(&p());
        assert!(app.tabs().unwrap().closed.contains("a"));
    }
    #[test]
    fn eight_workers_in_placed_with_no_cell_get_workers_tabs_also_when_their_program_is_outdated() {
        let names: Vec<String> = (1..=12).map(|n| format!("w{n}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut app = app_with(&refs);
        // The first four are in a full workers tab; the other eight were placed once and lost
        // their cells. Some run a program that has been updated on disk since (`stale`).
        let doc = json!({"tabs": [{"id": "t1", "name": "workers 1", "pinned": false, "tree":
            {"split": "right", "ratio": 500,
             "a": {"split": "down", "ratio": 500,
                   "a": {"cell": "c1", "agent": "w1", "machine": ""}, "b": {"cell": "c2", "agent": "w2", "machine": ""}},
             "b": {"split": "down", "ratio": 500,
                   "a": {"cell": "c3", "agent": "w3", "machine": ""}, "b": {"cell": "c4", "agent": "w4", "machine": ""}}}}],
            "placed": names, "closed": []});
        app.settle_tabs(&p());
        assert!(app.adopt_layout(&p(), &doc));
        for (i, a) in app.agents.iter_mut().enumerate() {
            a.stale = i % 2 == 0;
        }
        app.settle_tabs(&p());
        assert_eq!(
            cells_by_tab(&app).len(),
            1,
            "nothing yet: the wait is not over"
        );
        age_lost(&mut app);
        app.settle_tabs(&p());
        let tabs = cells_by_tab(&app);
        let shown: usize = tabs.iter().map(|(_, a)| a.iter().flatten().count()).sum();
        assert_eq!(shown, 12, "every worker has a cell: {tabs:?}");
        assert_eq!(
            tabs.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            ["workers 1", "workers 2", "workers 3"],
            "four to a tab"
        );
        app.settle_tabs(&p());
        assert_eq!(cells_by_tab(&app), tabs, "settled");
    }
    fn set_status(app: &mut App, name: &str, status: &str) {
        for a in app.agents.iter_mut().filter(|a| a.name == name) {
            a.status = status.into();
        }
    }
    fn flag_main(app: &mut App, name: &str) {
        for a in app.agents.iter_mut() {
            a.main = Some(a.name == name);
        }
    }
    #[test]
    fn a_main_the_person_sets_takes_a_main_tab_at_the_front_at_once_whatever_the_tab_is_called() {
        // Alone in a tab of its own name, and the person is in its cell: the tab becomes `main`, first.
        let mut app = app_with(&["a", "b"]);
        app.settle_tabs(&p());
        let b = app.cell_of(&a_id("b")).unwrap().2;
        app.tabs.get_mut(&p()).unwrap().remove_cell(b);
        let at = app.tabs.get_mut(&p()).unwrap().list.len();
        app.tabs.get_mut(&p()).unwrap().insert_tab(at, "notes", b);
        app.goto_cell(b);
        assert_eq!(tab_names(&app), ["workers 1", "notes"]);
        flag_main(&mut app, "b");
        app.settle_tabs(&p());
        assert_eq!(tab_names(&app), ["main", "workers 1"]);
        assert_eq!(app.focused(), b, "the keyboard stays in the main");
        // With other agents in its tab: the main goes to a `main` tab at the front, the keyboard follows it.
        let mut app = app_with(&["a", "b", "c"]);
        app.settle_tabs(&p());
        let tabs = app.tabs.get_mut(&p()).unwrap();
        tabs.list[0].name = "notes".into();
        let b = app.cell_of(&a_id("b")).unwrap().2;
        app.goto_cell(b);
        flag_main(&mut app, "b");
        app.settle_tabs(&p());
        assert_eq!(tab_names(&app), ["main", "notes"]);
        assert_eq!(tab_agents(&app, 0), ["b"]);
        assert_eq!(tab_agents(&app, 1), ["a", "c"]);
        assert_eq!(app.focused(), b);
    }
    #[test]
    fn a_main_any_caller_sets_moves_alone_within_one_settle_and_keeps_focus() {
        for focused_main in [false, true] {
            for owner in [false, true] {
                let mut app = app_with(&["a", "b"]);
                app.settle_tabs(&p());
                app.tabs.get_mut(&p()).unwrap().list[0].name = "notes".into();
                let a = app.cell_of(&a_id("a")).unwrap().2;
                let b = app.cell_of(&a_id("b")).unwrap().2;
                let focus = if focused_main { b } else { a };
                app.goto_cell(focus);
                let doc = app.layout_doc(&p()).unwrap();
                app.shared.insert(p(), shared::Shared::at(1, &doc));
                app.arranges_here = owner;
                flag_main(&mut app, "b");
                app.settle_tabs(&p());
                if owner {
                    assert_eq!(
                        tab_names(&app),
                        ["notes"],
                        "the owner, not this viewer, arranges the main"
                    );
                    let before = app.layout_doc(&p());
                    app.arrange_main(&p());
                    assert_eq!(app.layout_doc(&p()), before);
                } else {
                    assert_eq!(tab_names(&app), ["main", "notes"]);
                    assert_eq!(tab_agents(&app, 0), ["b"]);
                }
                assert_eq!(app.focused(), focus);
            }
        }
    }
    fn menu_labels(app: &App) -> Vec<String> {
        match &app.modal {
            Some(Modal::Menu { items, .. }) => items.iter().map(|(t, _)| t.clone()).collect(),
            _ => vec![],
        }
    }
    #[test]
    fn end_session_is_in_the_agent_menu_and_the_cell_menu_but_not_for_a_running_main() {
        let mut app = app_with(&["p-main", "w1"]);
        app.machines[0].projects = vec![("p".into(), "/p".into())];
        app.settle_tabs(&p());
        let has = |app: &App| menu_labels(app).iter().any(|l| l == "End session…");
        app.agent_menu(&a_id("w1"), 0, 0);
        assert!(has(&app), "a running worker");
        app.agent_menu(&a_id("p-main"), 0, 0);
        assert!(!has(&app), "not a running main");
        set_status(&mut app, "p-main", "stopped");
        app.agent_menu(&a_id("p-main"), 0, 0);
        assert!(has(&app), "a stopped main");
        set_status(&mut app, "w1", "stopped");
        app.agent_menu(&a_id("w1"), 0, 0);
        assert!(has(&app), "a stopped worker, next to Remove");
        // The cell menu of the cell showing the agent.
        let cell = app.cell_of(&a_id("w1")).unwrap().2;
        app.cell_menu(cell, 0, 0);
        assert!(has(&app));
        set_status(&mut app, "w1", "idle");
        set_status(&mut app, "p-main", "idle");
        let main_cell = app.cell_of(&a_id("p-main")).unwrap().2;
        app.cell_menu(main_cell, 0, 0);
        assert!(!has(&app), "the cell of a running main");
    }
    #[test]
    fn a_project_this_app_renamed_keeps_its_tabs_place_and_fold_under_the_new_name() {
        let mut app = app_with(&["p-main", "w1"]);
        app.machines[0].projects = vec![("p".into(), "/p".into())];
        app.settle_tabs(&p());
        let q = Id::new("", "q");
        let tabs = app.tabs_json();
        app.open_stopped.insert(p());
        app.projects.rename(&Id::new("", "x"), &Id::new("", "y"));
        app.project_renamed(&p(), q.clone());
        assert_eq!(app.project, Some(q.clone()), "it stays on screen");
        assert!(app.tabs.contains_key(&q) && !app.tabs.contains_key(&p()));
        assert!(app.open_stopped.contains(&q) && !app.open_stopped.contains(&p()));
        let now = app.tabs_json();
        assert_eq!(now[0]["project"], "q");
        assert_eq!(now[0]["tabs"], tabs[0]["tabs"], "the same tabs");
        assert!(app.projects.pending(), "written with the next save");
    }
    #[test]
    fn ending_a_session_asks_once_naming_the_session_its_project_and_the_computer() {
        let mut app = app_with(&["w1"]);
        app.settle_tabs(&p());
        app.confirm_end(&a_id("w1"));
        match &app.modal {
            Some(Modal::Confirm {
                text, act, button, ..
            }) => {
                assert!(text.contains("w1") && text.contains("project p"), "{text}");
                assert!(text.contains(&app.label("")), "the computer: {text}");
                assert_eq!(*button, "End session");
                assert!(matches!(act, Act::End(a, _) if a.name == "w1"));
            }
            other => panic!("a confirmation: {}", other.is_some()),
        }
    }
    #[test]
    fn a_new_assignment_reopens_its_main_but_a_later_close_stays_closed() {
        let mut app = app_with(&["a", "b"]);
        app.settle_tabs(&p());
        let cell = app.cell_of(&a_id("b")).unwrap().2;
        app.close_pane(cell);
        flag_main(&mut app, "b");
        app.settle_tabs(&p());
        assert_eq!(tab_agents(&app, 0), ["b"]);
        let cell = app.cell_of(&a_id("b")).unwrap().2;
        app.goto_cell(cell);
        app.close_pane(cell);
        app.settle_tabs(&p());
        assert!(app.cell_of(&a_id("b")).is_none());
    }
    #[test]
    fn docked_cells_round_trip_through_the_existing_owner_operations() {
        for group in [false, true] {
            for side in [None, Some(Side::Left), Some(Side::Down)] {
                let mut app = app_with(&["p-main", "w1", "w2", "w3", "w4"]);
                app.settle_tabs(&p());
                let original = app.layout_doc(&p()).unwrap();
                let main = app.cell_of(&a_id("p-main")).unwrap().2;
                let worker = app.cell_of(&a_id("w1")).unwrap().2;
                if group {
                    // A group of four cannot join one: use a two-pane source.
                    let w3 = app.cell_of(&a_id("w3")).unwrap().2;
                    let w4 = app.cell_of(&a_id("w4")).unwrap().2;
                    let tabs = app.tabs.get_mut(&p()).unwrap();
                    tabs.remove_cell(w3);
                    tabs.remove_cell(w4);
                    tabs.insert_tab(2, "extra", w3);
                    tabs.add_cell(2, w4, app.term);
                }
                let before = app.layout_doc(&p()).unwrap();
                let carry = if group {
                    let tab = app.tabs().unwrap().locate(worker).unwrap().0;
                    tabs::Carry::Tab(app.tabs().unwrap().list[tab].id.clone())
                } else {
                    tabs::Carry::Pane(worker)
                };
                app.tabs
                    .get_mut(&p())
                    .unwrap()
                    .dock(&carry, &tabs::Drop::Pane(main, side), app.term)
                    .unwrap();
                let after = app.layout_doc(&p()).unwrap();
                let ctx = ops::Ctx {
                    sessions: app
                        .agents
                        .iter()
                        .map(|a| ops::Session {
                            name: a.name.clone(),
                            agent_id: a.agent_id.clone(),
                            role: if a.name == "p-main" {
                                ops::Role::Main
                            } else {
                                ops::Role::Worker
                            },
                            stopped: false,
                        })
                        .collect(),
                    ..Default::default()
                };
                let mut owner = ops::Doc::parse(&before, "seed");
                for (i, value) in ops::diff(&before, &after).into_iter().enumerate() {
                    let op = serde_json::from_value::<ops::Op>(value).unwrap();
                    assert!(!matches!(
                        owner.apply(&op, &format!("op-{i}"), i as u64 + 1, &ctx),
                        ops::Outcome::Refused(_)
                    ));
                }
                assert!(
                    ops::diff(&after, &owner.to_json()).is_empty(),
                    "expected {after}, owner {}",
                    owner.to_json()
                );
                assert!(ops::diff(&owner.to_json(), &after).is_empty());
                let mut expected = original["tabs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|t| {
                        fn cells(tree: &Value, out: &mut Vec<String>) {
                            if tree.get("split").is_some() {
                                cells(&tree["a"], out);
                                cells(&tree["b"], out);
                            } else {
                                out.push(tree["cell"].as_str().unwrap().to_string());
                            }
                        }
                        let mut out = vec![];
                        cells(&t["tree"], &mut out);
                        out
                    })
                    .collect::<Vec<_>>();
                let mut actual = app
                    .tabs()
                    .unwrap()
                    .cells()
                    .iter()
                    .map(|c| app.panes[c].cid.clone())
                    .collect::<Vec<_>>();
                expected.sort();
                actual.sort();
                assert_eq!(actual, expected);
            }
        }
    }
    fn key_of(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }
    #[test]
    fn a_tab_is_renamed_from_its_menu_and_moved_along_the_bar_and_the_keyboard_keeps_to_it() {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "tmux".into()).unwrap();
        let mut app = app_with(&["a", "b", "c", "d", "e"]);
        app.settle_tabs(&p());
        assert_eq!(tab_names(&app), ["workers 1", "workers 2"]);
        app.tab_menu(1, 0, 0);
        assert!(menu_labels(&app).iter().any(|l| l == "Rename tab…"));
        app.rename_modal(1);
        // The first key replaces the old name; Backspace edits; Enter keeps it.
        for c in "notes!".chars() {
            app.modal_key(&core, key_of(KeyCode::Char(c)));
        }
        app.modal_key(&core, key_of(KeyCode::Backspace));
        app.modal_key(&core, key_of(KeyCode::Enter));
        assert_eq!(tab_names(&app), ["workers 1", "notes"]);
        assert!(app.modal.is_none());
        // Escape or an empty name leaves it as it was.
        app.rename_modal(1);
        app.modal_key(&core, key_of(KeyCode::Backspace));
        app.modal_key(&core, key_of(KeyCode::Enter));
        assert_eq!(tab_names(&app), ["workers 1", "notes"], "empty: no rename");
        app.rename_modal(0);
        app.modal_key(&core, key_of(KeyCode::Char('x')));
        app.modal_key(&core, key_of(KeyCode::Esc));
        assert_eq!(tab_names(&app), ["workers 1", "notes"]);
        // Moving: the tab on screen stays the one the person is on.
        app.activate_tab(1);
        app.action(&core, Action::MoveTabLeft);
        assert_eq!(tab_names(&app), ["notes", "workers 1"]);
        assert_eq!(app.tabs().unwrap().active, 0, "the same tab is on screen");
        app.action(&core, Action::MoveTabLeft);
        assert_eq!(tab_names(&app), ["notes", "workers 1"], "already first");
        app.action(&core, Action::MoveTabRight);
        assert_eq!(tab_names(&app), ["workers 1", "notes"]);
        // The document the tabs go to carries both: order and name.
        let doc = app.layout_doc(&p()).unwrap();
        assert_eq!(doc["tabs"][1]["name"], "notes");
    }
    #[test]
    fn the_memory_view_opens_beside_the_cell_in_use_and_q_brings_the_project_back() {
        let mut app = app_with(&["a"]);
        app.settle_tabs(&p());
        let cell = app.cell_of(&a_id("a")).unwrap().2;
        let before = tab_names(&app);
        app.open_memory("");
        assert_eq!(
            app.project.as_ref().map(|p| p.name.as_str()),
            Some(crate::memory::PROJECT)
        );
        let cells = app.tabs().unwrap().cells();
        let kinds: Vec<(bool, bool)> = cells
            .iter()
            .map(|c| (app.panes[c].agent.is_some(), app.is_memory_cell(*c)))
            .collect();
        assert_eq!(
            kinds,
            [(true, false), (false, true)],
            "the agent beside the notes"
        );
        let memory_cell = app.focused();
        assert!(app.is_memory_cell(memory_cell));
        // q closes the notes (also when they are the only cell), and the real cell is as it was.
        assert!(app.memory_key(memory_cell, key_of(KeyCode::Char('q'))));
        assert_eq!(app.project, Some(p()));
        assert_eq!(tab_names(&app), before);
        assert_eq!(app.cell_of(&a_id("a")).unwrap().2, cell);
        assert!(!app.tabs.contains_key(&Id::new("", crate::memory::PROJECT)));
        // With nothing in use, the notes are alone and still close.
        app.set_project(None);
        app.open_memory("");
        let only = app.focused();
        app.close_pane(only);
        assert_eq!(app.project, None);
    }
    /// The rows can shrink under the selection (sessions closed elsewhere): a key never reads
    /// past the end of the list.
    #[test]
    fn a_sidebar_key_after_the_rows_shrank_keeps_the_selection_in_the_list() {
        let mut app = app_with(&["w1"]);
        app.machines[0].projects = vec![("p".into(), "/p".into())];
        let root = tempfile::tempdir().unwrap();
        let core = Core::new(root.path().join("state"), "/not/tmux".into()).unwrap();
        let len = app.side_rows().len();
        for key in [KeyCode::Up, KeyCode::Down, KeyCode::Enter, KeyCode::Left] {
            app.in_sidebar = true;
            app.side_sel = len + 3;
            app.sidebar_key(&core, key_of(key));
            assert!(
                app.side_sel < len,
                "{key:?} left the selection at {}",
                app.side_sel
            );
        }
    }
    #[test]
    fn a_project_without_a_main_here_shows_the_main_on_another_computer() {
        let mut app = app_with(&["w"]);
        app.machines.push(Mach::for_test("two", "host-b"));
        for m in &mut app.machines {
            m.projects = vec![("p".into(), "/p".into())];
        }
        app.agents.push(agent_on("two", "p-main", "idle"));
        let at = |app: &App| -> Vec<(usize, Id)> {
            let rows = app.side_rows();
            rows.iter()
                .enumerate()
                .filter_map(|(i, r)| match r {
                    SideRow::MainAt(m) => Some((i, m.clone())),
                    _ => None,
                })
                .collect()
        };
        let rows = app.side_rows();
        let here = rows
            .iter()
            .position(|r| *r == SideRow::Project(p()))
            .unwrap();
        // Right under this computer's project, once; the computer with the main shows none.
        assert_eq!(at(&app), [(here + 1, Id::new("two", "p-main"))]);
        // Enter on it opens that main.
        app.in_sidebar = true;
        app.side_sel = here + 1;
        let root = tempfile::tempdir().unwrap();
        let core = Core::new(root.path().join("state"), "/not/tmux".into()).unwrap();
        app.sidebar_key(&core, key_of(KeyCode::Enter));
        assert_eq!(app.project, Some(Id::new("two", "p")));
        // A main here: the line goes.
        app.agents.push(agent("p-main", "idle"));
        assert!(at(&app).is_empty());
    }
    #[test]
    fn a_computer_that_dropped_is_away_in_words_and_its_agents_are_not_drawn_as_live() {
        let mut app = app_with(&["a"]);
        app.machines.push(Mach::for_test("two", "host-b"));
        app.agents.push(agent_on("two", "r-a", "idle"));
        app.machines[1].set_away_at(1_700_000_000);
        app.sidebar_w = 40;
        let notes = |app: &App| -> Vec<String> {
            app.side_rows()
                .into_iter()
                .filter_map(|r| match r {
                    SideRow::Note(t) if t != "no pctl server here" => Some(t),
                    _ => None,
                })
                .collect()
        };
        let said = notes(&app);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].starts_with("away since ") && said[0].ends_with(" · retrying"),
            "{said:?}"
        );
        app.sidebar_w = 20;
        let said = notes(&app);
        assert!(
            said.len() == 2 && said[1] == "retrying",
            "two short rows when narrow: {said:?}"
        );
        let r_a = app.agents.iter().find(|a| a.name == "r-a").unwrap().clone();
        assert_eq!(app.agent_glyph(&r_a).0, "?");
        assert_eq!(app.agent_glyph(&agent("a", "idle")).0, "●");
    }
    #[test]
    fn remote_terminal_colours_belong_to_each_viewer() {
        use ratatui::{Terminal, backend::TestBackend};
        let captured = term::parse_capture("\x1b[31mA\x1b[38;5;123mB\x1b[38;2;7;8;9mC\x1b[0mD");
        for palette in [
            ThemeName::Portal.device_palette(false),
            ThemeName::Nebula.palette(),
        ] {
            let mut app = app_with(&[]);
            app.machines[0].id = "other".into();
            app.agents = vec![agent_on("other", "a", "idle")];
            let project = Id::new("other", "p");
            app.set_project(Some(project.clone()));
            app.settle_tabs(&project);
            app.pal = palette;
            let cell = app.cell_of(&Id::new("other", "a")).unwrap().2;
            let area = Rect::new(0, 0, 20, 4);
            let pane = app.panes.get_mut(&cell).unwrap();
            pane.inner = area;
            pane.view.owner = ("other".into(), "%1".into());
            pane.view.size = (20, 4);
            pane.view.rows = captured.clone();
            let mut term = Terminal::new(TestBackend::new(20, 4)).unwrap();
            term.draw(|f| app.render_pane(f, cell, area, &project, true))
                .unwrap();
            let buffer = term.backend().buffer();
            assert_eq!(buffer[(0, 0)].symbol(), "A");
            // Each viewer's palette decides (`Palette::cell`): a dark one keeps the 256-colour and
            // RGB colours as sent, a light one lifts them to read on its ground.
            let shown = |c: Option<Color>| palette.cell(c, None, false).0;
            assert_eq!(buffer[(0, 0)].fg, shown(Some(Color::Indexed(1))));
            assert_eq!(buffer[(1, 0)].fg, shown(Some(Color::Indexed(123))));
            assert_eq!(buffer[(2, 0)].fg, shown(Some(Color::Rgb(7, 8, 9))));
            assert_eq!(buffer[(3, 0)].fg, palette.term_fg);
            assert_eq!(buffer[(3, 0)].bg, palette.term_bg);
            if !palette.light() {
                assert_eq!(buffer[(1, 0)].fg, Color::Indexed(123));
                assert_eq!(buffer[(2, 0)].fg, Color::Rgb(7, 8, 9));
            }
            assert_eq!(app.panes[&cell].view.rows, captured);
        }
    }
    #[test]
    fn another_apps_larger_pane_is_labelled_and_a_smaller_one_is_padded() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = app_with(&["a"]);
        app.settle_tabs(&p());
        let (.., cell) = app.cell_of(&a_id("a")).unwrap();
        let area = Rect::new(0, 0, 64, 10);
        let render = |app: &mut App| {
            let mut term = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
            term.draw(|f| app.render_pane(f, cell, area, &p(), true))
                .unwrap();
            term.backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect::<String>()
        };
        let pane = app.panes.get_mut(&cell).unwrap();
        pane.inner = area;
        pane.view.owner = (String::new(), "%1".into());
        pane.view.size = (80, 12);
        pane.view.rows = term::parse_capture(
            &(1..=12)
                .map(|n| format!("row{n}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let shown = render(&mut app);
        assert!(
            shown.contains("sized for active app (80×12) · any key takes it"),
            "{shown}"
        );
        assert!(
            shown.contains("row12"),
            "the input edge remains visible: {shown}"
        );
        let pane = app.panes.get_mut(&cell).unwrap();
        pane.view.size = (20, 2);
        pane.view.rows = term::parse_capture("small\ninput");
        let shown = render(&mut app);
        assert!(shown.starts_with("small"));
        assert!(shown.contains("input") && !shown.contains("sized for"));
        assert!(shown.ends_with(&" ".repeat(64 * 8)), "padding: {shown}");
    }
    #[test]
    fn a_run_that_ended_shows_the_card_at_once_with_restart_and_exit_to_shell() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = app_with(&["a", "b", "p-main"]);
        app.settle_tabs(&p());
        set_status(&mut app, "a", "stopped");
        set_status(&mut app, "p-main", "stopped");
        let text = |app: &mut App, name: &str| {
            let (.., cell) = app.cell_of(&a_id(name)).unwrap();
            let mut term = Terminal::new(TestBackend::new(60, 10)).unwrap();
            term.draw(|f| app.render_pane(f, cell, f.area(), &p(), true))
                .unwrap();
            let shown: String = term
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect();
            (cell, shown)
        };
        let card = |shown: &str, name: &str| {
            shown.contains(&format!("{name} is stopped."))
                && shown.contains(&format!("Restart {name}"))
                && shown.contains("Exit to shell")
                && !shown.contains("Start a new conversation")
                && !shown.contains("Ending")
        };
        let (_, shown) = text(&mut app, "a");
        assert!(card(&shown, "a"), "{shown}");
        // Just ended: the card at once, not a wait for anything.
        app.ended_runs.insert(a_id("a"), Instant::now());
        let (_, shown) = text(&mut app, "a");
        assert!(card(&shown, "a"), "{shown}");
        // A dead pane (the program quit, not stopped yet): the card too.
        set_status(&mut app, "b", "exited");
        let (_, shown) = text(&mut app, "b");
        assert!(card(&shown, "b"), "{shown}");
        // The main the same.
        app.ended_runs.insert(a_id("p-main"), Instant::now());
        let (_, shown) = text(&mut app, "p-main");
        assert!(card(&shown, "p-main"), "{shown}");
    }
    #[test]
    fn a_session_that_quit_is_offered_start_and_remove_like_a_stopped_one() {
        let mut app = app_with(&["w1"]);
        app.settle_tabs(&p());
        set_status(&mut app, "w1", "exited");
        app.agent_menu(&a_id("w1"), 0, 0);
        let labels = menu_labels(&app);
        assert!(labels.iter().any(|l| l == "Start"), "{labels:?}");
        assert!(labels.iter().any(|l| l.starts_with("Remove from the list")));
        assert!(
            !labels
                .iter()
                .any(|l| l.starts_with("Restart") || l.starts_with("Stop"))
        );
    }
    #[test]
    fn the_status_line_keeps_help_and_leave_down_to_forty_columns() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = app_with(&["a"]);
        app.settle_tabs(&p());
        for (width, theme, help, leave) in [
            (120, true, true, true),
            (40, false, true, true),
            (30, false, false, true),
        ] {
            app.hits.clear();
            let mut term = Terminal::new(TestBackend::new(width, 1)).unwrap();
            term.draw(|f| app.render_status(f, f.area())).unwrap();
            let has = |h: Hit| app.hits.iter().any(|(_, x)| *x == h);
            assert_eq!(
                (has(Hit::Theme), has(Hit::Help), has(Hit::Detach)),
                (theme, help, leave),
                "at {width}"
            );
        }
    }
    #[test]
    fn a_question_wraps_at_spaces_and_splits_only_a_word_longer_than_its_line() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = app_with(&["w1"]);
        let long = "x".repeat(90);
        app.modal = Some(Modal::Confirm {
            scroll: 0,
            text: format!(
                "Remove project tabproj (on host-a-rather-long-name)? 2 sessions end; their conversations and worktrees are kept. 1 documents leave the lists. The folder is untouched. {long}"
            ),
            button: "Remove project",
            act: Act::Projects,
        });
        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        term.draw(|f| app.render_modal(f, f.area())).unwrap();
        let buf = term.backend().buffer().clone();
        let rows: Vec<String> = (0..30)
            .map(|y| {
                let row: String = (0..100).map(|x| buf[(x, y)].symbol()).collect();
                row.trim_matches(|c: char| c == ' ' || c == '│').to_string()
            })
            .collect();
        let words: Vec<&str> = rows.iter().flat_map(|r| r.split_whitespace()).collect();
        let Some(Modal::Confirm { text, .. }) = &app.modal else {
            unreachable!()
        };
        for word in text.split_whitespace().filter(|w| *w != long) {
            assert!(words.contains(&word), "{word} is split: {rows:#?}");
        }
        assert!(
            words
                .iter()
                .any(|w| w.chars().all(|c| c == 'x') && w.len() < 90),
            "a word longer than the line is split: {rows:#?}"
        );
    }
    /// What the status line shows at `width` columns, as text.
    fn status_text(app: &mut App, width: u16) -> String {
        use ratatui::{Terminal, backend::TestBackend};
        let mut term = Terminal::new(TestBackend::new(width, 1)).unwrap();
        term.draw(|f| app.render_status(f, f.area())).unwrap();
        let buf = term.backend().buffer().clone();
        (0..width)
            .map(|x| buf[(x, 0)].symbol().to_string())
            .collect()
    }
    #[test]
    fn a_notice_keeps_its_whole_text_and_the_label_of_the_agent_is_what_is_cut() {
        let mut app = app_with(&["a-rather-long-agent-name"]);
        app.settle_tabs(&p());
        for a in &mut app.agents {
            a.project = "a-long-project-name".into();
        }
        let notice = "No viewer (xdg-open) or listener";
        // No notice: the label runs on and is cut at the buttons, as before.
        let plain = status_text(&mut app, 100);
        assert!(plain.contains("a-rather-long-agent-name"), "{plain}");
        app.say(notice);
        // With one: the whole notice shows at 100 columns, the label is cut with an ellipsis (the
        // project and a few characters of the name stay).
        let at_100 = status_text(&mut app, 100);
        assert!(at_100.contains(notice), "{at_100}");
        assert!(at_100.contains("a-long-project-name"), "{at_100}");
        assert!(
            at_100.contains('…') && !at_100.contains("a-rather-long-agent-name"),
            "{at_100}"
        );
        assert!(at_100.contains("Leave"), "the buttons stay: {at_100}");
        // Narrower, the label goes altogether (under 14 columns of it) and the notice still shows.
        let at_80 = status_text(&mut app, 80);
        assert!(
            at_80.contains(notice) && !at_80.contains("a-long-project"),
            "{at_80}"
        );
        // A notice wider than the line is cut itself; nothing else is left to show.
        let at_30 = status_text(&mut app, 30);
        assert!(at_30.contains("No view") && at_30.contains('…'), "{at_30}");
        // A short label and a short notice both stay whole.
        let mut app = app_with(&["a"]);
        app.settle_tabs(&p());
        app.say(notice);
        let short = status_text(&mut app, 100);
        assert!(
            short.contains(notice) && short.contains(" a ") && !short.contains('…'),
            "{short}"
        );
    }
    #[test]
    fn a_run_that_ended_is_found_by_its_status_before_and_exited_counts_as_stopped() {
        let mut app = app_with(&["a", "b", "c", "p-main"]);
        let before: HashMap<Id, String> = app
            .agents
            .iter()
            .map(|a| (a.id(), "idle".to_string()))
            .collect();
        set_status(&mut app, "a", "stopped");
        set_status(&mut app, "b", "exited");
        let mut found: Vec<String> = app
            .runs_ended("", &before)
            .into_iter()
            .map(|i| i.name)
            .collect();
        found.sort();
        assert_eq!(found, ["a", "b"], "c still runs");
        // Already ended at the last list, or only just seen: nothing to do.
        let mut before = before;
        before.insert(a_id("a"), "stopped".into());
        before.remove(&a_id("b"));
        assert!(app.runs_ended("", &before).is_empty());
        // Exited frees its cell like stopped, but the main keeps one.
        set_status(&mut app, "p-main", "exited");
        app.settle_tabs(&p());
        for name in ["a", "b", "p-main"] {
            app.stopped_since
                .insert(a_id(name), Instant::now() - Duration::from_secs(60));
        }
        app.release_stopped("");
        assert!(app.cell_of(&a_id("b")).is_none() && app.cell_of(&a_id("a")).is_none());
        assert!(app.cell_of(&a_id("c")).is_some());
        // Exited folds into the stopped row.
        app.machines[0].projects = vec![("p".into(), "/p".into())];
        let rows = app.side_rows();
        assert!(
            rows.iter()
                .any(|r| matches!(r, SideRow::Stopped(_, n) if *n == 2)),
            "a and b fold: {rows:?}"
        );
    }
    #[test]
    fn a_session_that_runs_again_before_the_wait_is_over_is_not_taken_for_an_end() {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "tmux".into()).unwrap();
        let mut app = app_with(&["a", "b"]);
        app.settle_tabs(&p());
        set_status(&mut app, "a", "stopped");
        set_status(&mut app, "b", "stopped");
        app.ended_runs.insert(a_id("a"), Instant::now());
        app.ended_runs.insert(a_id("b"), Instant::now());
        // Not yet: both wait.
        assert!(!app.convert_ended(&core));
        assert_eq!(app.ended_runs.len(), 2);
        // b is running again (a restart): it is forgotten, a is still waiting.
        set_status(&mut app, "b", "idle");
        assert!(!app.convert_ended(&core));
        assert_eq!(app.ended_runs.keys().collect::<Vec<_>>(), [&a_id("a")]);
    }
    #[test]
    fn the_shell_exit_to_shell_opens_takes_the_sessions_cell_and_not_the_keyboard() {
        let mut app = app_with(&["a", "b"]);
        app.settle_tabs(&p());
        let (a_cell, b_cell) = (
            app.cell_of(&a_id("a")).unwrap().2,
            app.cell_of(&a_id("b")).unwrap().2,
        );
        app.goto_cell(a_cell);
        set_status(&mut app, "b", "exited");
        app.bash_opened(&p(), "p-bash1", b_cell, &a_id("b"));
        assert_eq!(
            app.panes[&b_cell].agent,
            Some(a_id("p-bash1")),
            "the cell of b holds the shell"
        );
        assert_eq!(app.focused(), a_cell, "the keyboard did not move");
        let t = app.tabs().unwrap();
        assert!(t.placed.contains("p-bash1") && !t.placed.contains("b"));
        // The person put something else in the cell meanwhile: it is left alone.
        let mut app = app_with(&["a", "b"]);
        app.settle_tabs(&p());
        let a_cell = app.cell_of(&a_id("a")).unwrap().2;
        app.bash_opened(&p(), "p-bash1", a_cell, &a_id("b"));
        assert_eq!(app.panes[&a_cell].agent, Some(a_id("a")));
    }
    #[test]
    fn zoom_keeps_the_previous_frame_while_the_resized_program_settles() {
        let mut app = app_with(&["a", "b"]);
        app.settle_tabs(&p());
        app.place();
        for id in app.visible() {
            let r = app.panes[&id].inner;
            app.show(
                id,
                Screen {
                    text: "old content".into(),
                    size: (r.width, r.height),
                    ..Screen::default()
                },
            );
        }
        let id = app.focused();
        app.zoom_cell();
        assert!(app.waiting_for_zoom());
        app.zoom_until = Some(Instant::now() + Duration::from_secs(60));
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path().join("state"), "/not/tmux".into()).unwrap();
        app.queue(&core, app.current().unwrap().clone(), true, "draft".into());
        app.flush_typed_when_free(&core);
        assert_eq!(
            app.typed.as_ref().unwrap().keys,
            vec![(true, "draft".into())]
        );
        let r = app.panes[&id].inner;
        app.show(
            id,
            Screen {
                text: "old content".into(),
                size: (r.width, r.height),
                ..Screen::default()
            },
        );
        assert!(
            app.waiting_for_zoom(),
            "tmux dimensions change before the program redraws"
        );
        app.show(
            id,
            Screen {
                text: "redrawn content".into(),
                size: (r.width, r.height),
                ..Screen::default()
            },
        );
        assert!(
            app.waiting_for_zoom(),
            "ordinary output is not a resize acknowledgement"
        );
        app.zoom_until = Some(Instant::now());
        assert!(
            !app.waiting_for_zoom(),
            "a silent program cannot hold the layout forever"
        );
        assert!(app.zoom_until.is_none());
        assert!(
            app.visible()
                .iter()
                .all(|id| app.panes[id].view.next.is_none()),
            "the first new layout must use fresh captures"
        );
    }
    #[test]
    fn taking_the_same_pane_layout_keeps_a_held_selection() {
        let mut app = app_with(&["p-main"]);
        app.settle_tabs(&p());
        let cell = app.focused();
        let start = (0, 0);
        let end = (0, 5);
        app.sel = Some((cell, start, end));
        let doc = app.layout_doc(&p()).unwrap();
        app.adopt_layout(&p(), &doc);
        assert_eq!(app.sel, Some((cell, start, end)));
    }
    #[test]
    fn a_zoomed_cell_stays_zoomed_when_the_shared_layout_is_taken() {
        let mut app = app_with(&["a", "b"]);
        app.settle_tabs(&p());
        assert!(app.tree().len() > 1);
        app.zoom_cell();
        assert!(app.tree().zoomed, "zoomed by the person");
        let doc = app.layout_doc(&p()).unwrap();
        app.adopt_layout(&p(), &doc);
        assert!(
            app.tree().zoomed,
            "still zoomed after the owner's layout was taken"
        );
        // The same cell stays in front, and the other cell was not given the zoom.
        let before = app.focused();
        app.adopt_layout(&p(), &doc);
        assert_eq!(app.focused(), before);
        // A tab that was not zoomed is not zoomed by taking the layout.
        let mut plain = app_with(&["a", "b"]);
        plain.settle_tabs(&p());
        let doc = plain.layout_doc(&p()).unwrap();
        plain.adopt_layout(&p(), &doc);
        assert!(!plain.tree().zoomed);
    }
    #[test]
    fn a_shell_that_quit_goes_with_its_cell_but_an_agent_or_the_main_that_quit_does_not() {
        let mut app = app_with(&["p-bash1", "p-bash-a1b2c3", "w1", "p-main"]);
        for (name, status, closes) in [
            ("p-bash1", "exited", true),
            ("p-bash1", "stopped", false),
            ("p-bash1", "idle", false),
            ("p-bash-a1b2c3", "exited", true),
            ("w1", "exited", false),
            ("p-main", "exited", false),
        ] {
            set_status(&mut app, name, status);
            let a = app.agents.iter().find(|a| a.name == name).unwrap();
            assert_eq!(place::closes_on_exit(a), closes, "{name} {status}");
        }
    }
    #[test]
    fn closing_the_cell_or_tab_of_a_session_that_is_not_running_removes_it_from_the_list() {
        let mut app = app_with(&["w1", "w2", "w3", "w4", "w5", "p-main"]);
        app.settle_tabs(&p());
        set_status(&mut app, "w1", "stopped");
        set_status(&mut app, "w2", "exited");
        set_status(&mut app, "p-main", "stopped");
        // A running session's cell: hidden only.
        let close = |app: &mut App, name: &str| {
            let c = app.cell_of(&a_id(name)).unwrap().2;
            app.goto_cell(c);
            app.close_pane(c);
        };
        close(&mut app, "w3");
        assert!(app.removing.is_empty());
        // A stopped one, an exited one: queued. The main: never.
        close(&mut app, "w1");
        close(&mut app, "w2");
        close(&mut app, "p-main");
        let mut queued: Vec<String> = app.removing.iter().map(|i| i.name.clone()).collect();
        queued.sort();
        assert_eq!(queued, ["w1", "w2"]);
        // A tab with a stopped and a running session: only the stopped one.
        app.removing.clear();
        let mut app = app_with(&["w1", "w2", "p-main"]);
        app.settle_tabs(&p());
        set_status(&mut app, "w1", "stopped");
        let t = app.cell_of(&a_id("w1")).unwrap().1;
        assert_eq!(app.cell_of(&a_id("w2")).unwrap().1, t);
        app.close_tab(t);
        let queued: Vec<String> = app.removing.iter().map(|i| i.name.clone()).collect();
        assert_eq!(queued, ["w1"]);
    }
    #[test]
    fn settling_the_tabs_with_nothing_to_change_keeps_a_selection_in_progress() {
        let mut app = app_with(&["a", "b"]);
        app.settle_tabs(&p());
        let cell = app.focused();
        app.sel = Some((cell, (1, 1), (4, 1)));
        for _ in 0..3 {
            app.settle_tabs(&p());
        }
        assert_eq!(
            app.sel,
            Some((cell, (1, 1), (4, 1))),
            "a drag is not cut off by a list"
        );
    }
    #[test]
    fn an_agent_the_app_let_go_of_is_not_counted_as_taken_out_by_the_person() {
        let mut app = app_with(&["a", "b"]);
        app.settle_tabs(&p());
        // A closed or stopped session leaves `placed` with its cell; it can be placed afresh later.
        let b = app.cell_of(&a_id("b")).unwrap().2;
        app.tabs.get_mut(&p()).unwrap().placed.remove("b");
        app.tabs.get_mut(&p()).unwrap().remove_cell(b);
        app.drop_cell(b);
        app.settle_tabs(&p());
        assert!(!app.tabs().unwrap().closed.contains("b"));
    }
    #[test]
    fn a_tab_whose_only_cell_repeats_an_agent_goes_instead_of_staying_empty() {
        let owner = ("two", "host-b");
        let mut app = app_seeing("host-a", owner, "", &[("", "w1"), ("", "w2")]);
        let p = Id::new("", "p");
        let leaf =
            |m: &str, n: &str| json!({"cell": format!("c-{m}-{n}"), "agent": n, "machine": m});
        // The second tab holds the same agents under a viewer's own id, which reads as the owner's.
        let doc = json!({"tabs": [
            {"id": "t1", "name": "workers 1", "pinned": false, "tree": {"split": "right", "ratio": 500, "a": leaf("", "w1"), "b": leaf("", "w2")}},
            {"id": "t2", "name": "workers 2", "pinned": false, "tree": leaf("old-label", "w1")}],
            "placed": ["w1", "w2"]});
        app.adopt_layout(&p, &doc);
        assert_eq!(
            cells_by_tab(&app),
            [(
                "workers 1".to_string(),
                vec![Some("w1".to_string()), Some("w2".to_string())]
            )]
        );
    }
    /// The same project before the repair: every worker twice, once as the owner's and once under
    /// the label a viewer has for the owner.
    fn doubled_layout() -> Value {
        let workers = |machine: &str, tab: &str| {
            let leaf = |n: u32| json!({"cell": format!("c-{tab}-{n}"), "agent": format!("w{n}"), "machine": machine});
            json!({"id": tab, "name": tab, "pinned": false, "tree": {"split": "right", "ratio": 500,
                "a": {"split": "down", "ratio": 500, "a": leaf(1), "b": leaf(2)},
                "b": {"split": "down", "ratio": 500, "a": leaf(3), "b": leaf(4)}}})
        };
        json!({"tabs": [
            {"id": "t-main", "name": "main", "pinned": false, "tree": {"cell": "c-main", "agent": "proj-main", "machine": ""}},
            workers("", "workers 1"), workers("own", "workers 2")],
            "placed": ["proj-main", "w1", "w2", "w3", "w4"]})
    }
    #[test]
    fn three_apps_with_their_own_labels_settle_on_one_layout_and_stop_writing() {
        let names: Vec<String> = ["proj-main", "proj-mate"]
            .into_iter()
            .map(String::from)
            .chain((1..=9).map(|n| format!("w{n}")))
            .collect();
        for (start, count) in [(emptied_layout().0, names.len()), (doubled_layout(), 5)] {
            let owner_agents: Vec<(&str, &str)> = names.iter().map(|n| ("", n.as_str())).collect();
            let viewer_agents: Vec<(&str, &str)> =
                names.iter().map(|n| ("own", n.as_str())).collect();
            let mut apps = [
                (
                    app_seeing("host-a", ("two", "host-b"), "", &owner_agents),
                    Id::new("", "p"),
                ),
                (
                    app_seeing("host-b", ("own", "host-a"), "own", &viewer_agents),
                    Id::new("own", "p"),
                ),
                (
                    app_seeing("host-c", ("own", "host-a"), "own", &viewer_agents),
                    Id::new("own", "p"),
                ),
            ];
            let mut stored = start;
            let mut quiet = 0;
            for round in 0..12 {
                let mut wrote = false;
                for (app, p) in &mut apps {
                    app.adopt_layout(p, &stored);
                    app.settle_tabs(p);
                    age_lost(app);
                    app.settle_tabs(p);
                    let mine = app.layout_doc(p).unwrap();
                    if mine != stored {
                        stored = mine;
                        wrote = true;
                    }
                }
                quiet = if wrote { 0 } else { quiet + 1 };
                if quiet == 2 {
                    break;
                }
                assert!(round < 11, "the apps keep rewriting the document: {stored}");
            }
            let in_cells: usize = stored["tabs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t.to_string().matches("\"agent\"").count())
                .sum();
            assert!(in_cells >= count, "every agent has a cell: {stored}");
            assert!(!stored.to_string().contains("\"own\""));
        }
    }
    #[test]
    fn a_document_with_a_viewers_own_ids_is_read_as_the_owners_agents_when_nothing_else_fits() {
        let at = |m: &str, n: &str| json!({"tabs": [{"id": "t", "name": "main", "tree": {"cell": "c", "machine": m, "agent": n}}]});
        let owner = app_seeing("host-a", ("two", "host-b"), "", &[("", "a"), ("two", "b")]);
        let p = Id::new("", "p");
        // An older app stored the label it has for the owner, which this app has no machine for.
        let read = owner.read_shared(&p, at("old-label", "a"));
        assert_eq!(read["tabs"][0]["tree"]["machine"], "");
        // The owner has no agent of that name: it stays an unknown computer, and is written back as it was.
        let read = owner.read_shared(&p, at("old-label", "ghost"));
        assert_eq!(read["tabs"][0]["tree"]["machine"], "old-label");
        assert_eq!(owner.to_shared(&p, read), at("old-label", "ghost"));
        // A label this app has is that computer, and a host is read as the machine with that host.
        for (shared, machine) in [("two", "two"), ("host-b", "two"), ("host-a", ""), ("", "")] {
            let read = owner.read_shared(&p, at(shared, "b"));
            assert_eq!(read["tabs"][0]["tree"]["machine"], machine, "{shared}");
        }
        // A viewer reading the label it gave the owner keeps it.
        let viewer = app_seeing(
            "host-b",
            ("one", "host-a"),
            "one",
            &[("one", "a"), ("", "b")],
        );
        let read = viewer.read_shared(&Id::new("one", "p"), at("one", "a"));
        assert_eq!(read["tabs"][0]["tree"]["machine"], "one");
    }
    #[test]
    fn documents_galleries_and_cards_are_renamed_like_agents() {
        let owner = app_seeing("host-a", ("two", "host-b"), "", &[("", "a")]);
        let p = Id::new("", "p");
        let mine = json!({"tabs": [{"tree": {"split": "right", "a":
            {"doc": {"machine": "two", "id": "d"}, "gallery": {"machine": "two", "project": "q"}},
            "b": {"card": {"machine": "", "id": "c"}}}}]});
        let shared = owner.to_shared(&p, mine.clone());
        assert_eq!(shared["tabs"][0]["tree"]["a"]["doc"]["machine"], "host-b");
        assert_eq!(
            shared["tabs"][0]["tree"]["a"]["gallery"]["machine"],
            "host-b"
        );
        assert_eq!(shared["tabs"][0]["tree"]["b"]["card"]["machine"], "");
        assert_eq!(owner.read_shared(&p, shared), mine);
    }
    #[test]
    fn a_newer_document_does_not_undo_what_this_app_changed_and_has_not_published_yet() {
        let mut app = app_with(&["p-main", "w1"]);
        app.settle_tabs(&p());
        let published = app.layout_doc(&p()).unwrap();
        let mut sh = shared::Shared::at(1, &published);
        // The person splits the main's cell: a new cell with the focus, not published yet.
        let main = app.cell_of(&a_id("p-main")).unwrap().2;
        app.goto_cell(main);
        app.split(Dir::Right);
        let split = app.focused();
        let cid = app.panes[&split].cid.clone();
        // Meanwhile another device renamed the other tab: that is what arrives.
        let mut theirs = published.clone();
        theirs["tabs"][1]["name"] = json!("crew");
        let answer = Ok(json!({"seq": 2, "doc": theirs}));
        app.layout_answer(&p(), &mut sh, shared::Wait::Get, answer);
        assert_eq!(tab_names(&app), ["main", "crew"], "their change is in");
        assert_eq!(app.tree().len(), 2, "and so is the split");
        assert_eq!(
            app.panes[&app.focused()].cid,
            cid,
            "the keyboard is still in the new cell"
        );
        assert_eq!(app.focused(), split, "in the very same pane");
    }
    #[test]
    fn an_agent_in_two_cells_of_a_document_stays_where_this_app_shows_it() {
        let mut app = app_with(&["p-main", "w1"]);
        app.settle_tabs(&p());
        // The person's split got a shell here; another app also placed the same shell, in the main tab.
        let main_cell = app.cell_of(&a_id("p-main")).unwrap().2;
        app.goto_cell(main_cell);
        app.split(Dir::Right);
        let mine = app.focused();
        let sh = Id::new("", "p-bash1");
        app.agents.push(agent("p-bash1", "idle"));
        app.panes.get_mut(&mine).unwrap().agent = Some(sh.clone());
        let my_cid = app.panes[&mine].cid.clone();
        let mut doc = app.layout_doc(&p()).unwrap();
        // The other app's copy has the shell in a cell of its own in the second tab as well.
        doc["tabs"][1]["tree"] = json!({"split": "right", "ratio": 500, "a": doc["tabs"][1]["tree"].clone(),
            "b": {"cell": "other-cell", "machine": "", "agent": "p-bash1"}});
        // Move mine to the later tab in the document so that "the first one" would be the other.
        let (t0, t1) = (doc["tabs"][0].clone(), doc["tabs"][1].clone());
        doc["tabs"] = json!([t1, t0]);
        assert!(app.adopt_layout(&p(), &doc));
        let (_, _, there) = app.cell_of(&sh).unwrap();
        assert_eq!(
            app.panes[&there].cid, my_cid,
            "the shell is in the cell this app showed it in"
        );
        let shells: usize = app
            .tabs()
            .unwrap()
            .list
            .iter()
            .map(|t| {
                t.tree
                    .leaves()
                    .iter()
                    .filter(|c| app.panes[**c].agent.as_ref() == Some(&sh))
                    .count()
            })
            .sum();
        assert_eq!(shells, 1);
        assert!(
            !app.panes.values().any(|p| p.cid == "other-cell"),
            "and the other cell is gone"
        );
    }
    #[test]
    fn a_cell_another_device_is_using_is_left_alone_and_a_request_is_acted_on_once() {
        let mut app = app_with(&["p-main", "w1", "w2"]);
        app.settle_tabs(&p());
        let main = a_id("p-main");
        app.goto_cell(app.cell_of(&main).unwrap().2);
        // Another app's person is in w1's cell (it said so in the owner's record).
        let w1 = app.cell_of(&a_id("w1")).unwrap().2;
        let cid = app.panes[&w1].cid.clone();
        app.foci
            .insert(String::new(), vec![("other".into(), "p".into(), cid)]);
        let err = app.place_worker(&main, &a_id("w1"), Way::Away).unwrap_err();
        assert!(err.contains("being used"), "{err}");
        let before = tab_agents(&app, 1);
        assert!(
            app.place_worker(&main, &a_id("w2"), Way::Beside).is_ok(),
            "w2 is nobody's"
        );
        assert_ne!(tab_agents(&app, 1), before);
        // A request is applied by the first app; a second one that sees it recorded skips it.
        let request = |seq| crate::place::Request {
            seq,
            project: "p".into(),
            by: "p-main".into(),
            who: "w2".into(),
            way: "away".into(),
        };
        app.placing.push((String::new(), request(5)));
        assert!(app.place_asked());
        assert_eq!(app.tabs.get(&p()).unwrap().applied_places, 5);
        assert!(app.cell_of(&a_id("w2")).is_some());
        let doc = app.layout_doc(&p()).unwrap();
        assert_eq!(doc["applied_places"], 5);
        app.placing.push((String::new(), request(5)));
        let mark = tab_agents(&app, 0);
        app.place_asked();
        assert_eq!(
            tab_agents(&app, 0),
            mark,
            "the same request again changes nothing"
        );
    }
    fn kind_row(id: &str, kind: &str, shown: u64) -> DocRow {
        DocRow {
            kind: kind.into(),
            shown,
            native: kind == "document",
            ..doc_row(id, "p-main", false)
        }
    }
    #[test]
    fn a_pdf_of_this_computer_is_a_card_when_there_is_a_renderer_and_one_of_another_is_not() {
        let local = kind_row("pf", "pdf", 1);
        assert_eq!(local.card(), pdf::available());
        let remote = DocRow {
            machine: "rm".into(),
            ..kind_row("pf", "pdf", 1)
        };
        assert!(
            !remote.card(),
            "a PDF of another computer is not drawn unless its owner draws it for a terminal with graphics"
        );
        let drawn = DocRow {
            drawn_there: true,
            ..remote
        };
        assert!(drawn.card(), "its owner draws it: a card");
        assert!(!kind_row("d", "document", 1).card());
        assert!(kind_row("pg", "page", 1).card() && kind_row("im", "image", 1).card());
    }
    #[test]
    fn the_projects_list_in_a_reader_cell_is_newest_first_folds_done_opens_here_and_is_kept_in_the_layout()
     {
        use super::shown::ShownEntry;
        use mdv::view::ShownAct;
        let (_d, core) = idle_core();
        let mut app = app_with(&["p-main"]);
        app.settle_tabs(&p());
        app.docs = vec![
            kind_row("old", "document", 10),
            kind_row("pg", "page", 30),
            kind_row("pf", "pdf", 20),
        ];
        app.done_docs = vec![DocRow {
            done: true,
            ..kind_row("gone", "image", 5)
        }];
        app.open_documents(&p());
        let cell = app.focused();
        assert!(app.is_doc_cell(cell));
        assert_eq!(
            app.panes[&cell].doc.as_ref().unwrap().list_only,
            Some(p()),
            "a reader cell made for the list"
        );
        let ids = |app: &App| -> Vec<String> {
            app.shown_entries(cell)
                .into_iter()
                .map(|e| match e {
                    ShownEntry::Item(d) => d.id,
                    ShownEntry::Done(n, open) => format!("done({n},{open})"),
                })
                .collect()
        };
        assert_eq!(
            ids(&app),
            ["pg", "pf", "old", "done(1,false)"],
            "newest first, done folded"
        );
        app.shown_effect(&core, cell, ShownAct::Open, 3);
        assert_eq!(ids(&app), ["pg", "pf", "old", "done(1,true)", "gone"]);
        // Asking for the list again finds the cell.
        app.open_documents(&p());
        assert_eq!(app.focused(), cell);
        // The cell is part of the layout (as the older apps' gallery cell) and comes back as a reader
        // cell with the list on another device.
        let doc = app.layout_doc(&p()).unwrap();
        let mut two = app_with(&["p-main"]);
        assert!(two.adopt_layout(&p(), &doc));
        assert!(two.tabs.values().flat_map(|t| t.cells()).any(|c| {
            two.panes[&c]
                .doc
                .as_ref()
                .is_some_and(|d| d.list_only.is_some())
        }));
        // A document opens in this cell, the list stays; a page goes the way the gallery sent it.
        app.shown_effect(&core, cell, ShownAct::Open, 2);
        assert_eq!(app.doc_cell_of(&Id::new("", "old")), Some(cell));
        assert!(app.panes[&cell].doc.as_ref().unwrap().list_only.is_none());
        assert_eq!(ids(&app), ["pg", "pf", "old", "done(1,true)", "gone"]);
        app.shown_effect(&core, cell, ShownAct::Open, 0);
        assert_eq!(
            app.doc_cell_of(&Id::new("", "old")),
            Some(cell),
            "a page leaves the cell alone"
        );
    }
    #[test]
    fn a_page_or_a_picture_opens_as_a_card_and_a_page_asked_for_beside_comes_as_one() {
        let mut app = app_with(&["p-main", "w1"]);
        app.settle_tabs(&p());
        let (_d, core) = idle_core();
        app.docs = vec![kind_row("pg", "page", 30), kind_row("im", "image", 20)];
        app.open_doc(&core, &Id::new("", "pg"));
        let cell = app.card_cell_of(&Id::new("", "pg")).expect("a card");
        assert_eq!(app.focused(), cell);
        assert_eq!(app.card_row(cell).map(|d| d.kind.as_str()), Some("page"));
        // The same page again finds the card.
        app.focus_index(0);
        app.open_doc(&core, &Id::new("", "pg"));
        assert_eq!(app.focused(), cell);
        // An agent's ask for a picture beside itself: a card next to the agent, no focus moved.
        let main = app.cell_of(&a_id("p-main")).unwrap().2;
        app.goto_cell(main);
        let ask = DocRow {
            open: Some("beside".into()),
            open_seq: 1,
            ..kind_row("im", "image", 20)
        };
        let before = app.focused();
        app.card_asked(&ask, true);
        let card = app.card_cell_of(&Id::new("", "im")).expect("a card beside");
        assert_ne!(card, before);
        assert_eq!(app.focused(), before, "the keyboard did not move");
        // The card says how it opens, and Enter on it without a listener says why not.
        assert_eq!(gallery::opens_in("page"), "the browser");
    }
    #[test]
    fn pdf_text_key_keeps_the_registered_card_while_b_is_browse() {
        let (_, core) = idle_core();
        let mut app = app_with(&["a"]);
        app.docs = vec![kind_row("pdf", "pdf", 20)];
        let cell = app.focused();
        app.put_card(cell, &Id::new("", "pdf"));
        app.card_key(
            &core,
            &KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE),
        );
        assert!(
            app.panes[&cell].card.is_some(),
            "t retains the PDF text action"
        );
        app.card_key(
            &core,
            &KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE),
        );
        assert!(app.panes[&cell].card.is_none());
        assert!(app.is_doc_cell(cell));
    }
    #[test]
    fn a_picture_card_is_drawn_by_the_terminal_only_when_it_can_and_goes_back_to_the_card() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = app_with(&["p-main"]);
        app.settle_tabs(&p());
        app.docs = vec![kind_row("im", "image", 20)];
        app.gfx.capture = Some(vec![]);
        let cell = app.cell_of(&a_id("p-main")).unwrap().2;
        app.put_card(cell, &Id::new("", "im"));
        let r = Rect::new(0, 0, 60, 20);
        let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
        let mut text = |app: &mut App| {
            term.draw(|f| app.render_card(f, cell, r)).unwrap();
            let b = term.backend().buffer().clone();
            (0..20)
                .map(|y| {
                    (0..60)
                        .map(|x| b[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        // The terminal cannot: the card, nothing placed.
        assert!(text(&mut app).contains("Enter opens it in the browser"));
        assert!(app.want_pics.is_empty());
        assert!(!app.sync_pictures());
        assert!(app.gfx.capture.as_ref().unwrap().is_empty());
        // It can, and the picture is read: one placement inside the cell, above the two text lines.
        app.gfx.caps.graphics_kitty = true;
        let held = |pic| gfx::Held {
            stamp: (20, 0, String::new()),
            pic,
            page: None,
        };
        app.pics.insert(
            gfx::MediaKey::Shown(Id::new("", "im")),
            held(gfx::Pic::Ready {
                img: 5,
                px: (1600, 800),
                png: vec![],
                epoch: app.gfx.epoch(),
            }),
        );
        let shown = text(&mut app);
        assert!(shown.contains("Doc im"));
        let &(c, img, at, _) = app.want_pics.last().unwrap();
        assert_eq!((c, img), (cell, 5));
        assert!(at.bottom() <= 18 && at.right() <= 60 && at.width > 1);
        app.sync_pictures();
        let sent = String::from_utf8_lossy(app.gfx.capture.as_ref().unwrap()).into_owned();
        assert!(sent.contains("a=p,i=5,p="), "{sent}");
        // Another frame of the same picture sends nothing more.
        let n = sent.len();
        text(&mut app);
        app.sync_pictures();
        assert_eq!(app.gfx.capture.as_ref().unwrap().len(), n);
        // The card is no longer on screen: the placement and the image are taken back.
        app.sync_pictures();
        let sent = String::from_utf8_lossy(app.gfx.capture.as_ref().unwrap()).into_owned();
        assert!(sent.contains("a=d,d=i,i=5,p="), "{sent}");
        assert!(sent.contains("a=d,d=I,i=5"), "{sent}");
        assert!(app.pics.is_empty());
        // A file past the limit, or one that failed to read, says why on the card.
        app.pics.insert(
            gfx::MediaKey::Shown(Id::new("", "im")),
            held(gfx::Pic::Failed("only a PNG is drawn in a cell".into())),
        );
        assert!(text(&mut app).contains("only a PNG is drawn in a cell"));
        app.docs[0].size = gfx::MAX_BYTES + (9 << 20);
        assert!(text(&mut app).contains("too big to draw here (13 MiB)"));
        // A write that fails ends pictures: the card again.
        app.docs[0].size = 0;
        app.pics.insert(
            gfx::MediaKey::Shown(Id::new("", "im")),
            held(gfx::Pic::Ready {
                img: 6,
                px: (10, 10),
                png: vec![],
                epoch: app.gfx.epoch(),
            }),
        );
        text(&mut app);
        app.gfx.caps.graphics_kitty = false;
        app.pics.clear();
        assert!(text(&mut app).contains("Enter opens it in the browser"));
    }
    #[test]
    fn a_refusal_from_the_terminal_sends_the_picture_back_to_its_card() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = app_with(&["p-main"]);
        app.gfx.capture = Some(vec![]);
        app.gfx.caps.graphics_kitty = true;
        let img = app.gfx.upload(b"x").unwrap();
        let epoch = app.gfx.epoch();
        let ready = || gfx::Held {
            stamp: (1, 0, String::new()),
            page: None,
            pic: gfx::Pic::Ready {
                img,
                px: (10, 10),
                png: vec![],
                epoch,
            },
        };
        let id = Id::new("", "im");
        // What the terminal sends as `Esc _ G <text> Esc \\`, as the input reads it.
        let answer = |app: &mut App, text: &str| {
            let alt = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT));
            let keys = std::iter::once(alt('_'))
                .chain(
                    text.chars()
                        .map(|c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))),
                )
                .chain([alt('\\')]);
            keys.map(|ev| app.gfx_reply(&ev)).collect::<Vec<_>>()
        };
        for text in [
            format!("Gi={img};OK"),
            format!("Gi={},p=1;ENOENT:no", img + 1),
            "Gi=notanumber;EBADPNG:x".into(),
        ] {
            app.pics.insert(gfx::MediaKey::Shown(id.clone()), ready());
            assert!(answer(&mut app, &text).iter().all(|taken| *taken), "{text}");
            assert!(
                matches!(
                    app.pics[&gfx::MediaKey::Shown(id.clone())].pic,
                    gfx::Pic::Ready { .. }
                ),
                "{text}"
            );
        }
        app.pics.insert(gfx::MediaKey::Shown(id.clone()), ready());
        assert!(
            answer(&mut app, &format!("Gi={img};EBADPNG:no decode"))
                .iter()
                .all(|t| *t)
        );
        let gfx::Pic::Failed(why) = &app.pics[&gfx::MediaKey::Shown(id.clone())].pic else {
            panic!("still drawn");
        };
        assert!(why.contains("EBADPNG:no decode"), "{why}");
        let sent = String::from_utf8_lossy(app.gfx.capture.as_ref().unwrap()).into_owned();
        assert!(sent.contains(&format!("a=d,d=I,i={img},")), "{sent}");
        // A key that is not the start of an answer, or one that breaks off, is the person's.
        let plain = Event::Key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
        assert!(!app.gfx_reply(&plain));
        assert!(app.gfx_reply(&Event::Key(KeyEvent::new(
            KeyCode::Char('_'),
            KeyModifiers::ALT
        ))));
        assert!(!app.gfx_reply(&Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE
        ))));
        assert!(!app.gfx_reply(&plain));
    }
    #[test]
    fn a_page_card_shows_a_window_of_its_picture_and_scrolls_by_rows() {
        let mut app = app_with(&["p-main"]);
        app.settle_tabs(&p());
        app.docs = vec![kind_row("pg", "page", 20)];
        app.gfx.capture = Some(vec![]);
        app.gfx.caps.graphics_kitty = true;
        let cell = app.cell_of(&a_id("p-main")).unwrap().2;
        let id = Id::new("", "pg");
        app.put_card(cell, &id);
        let (d, r) = (app.docs[0].clone(), Rect::new(0, 0, 60, 20));
        // Not rendered yet: the card, and the area to render for is noted.
        assert_eq!(app.picture_in(cell, &d, r), Err(None));
        assert_eq!(app.page_area[&gfx::MediaKey::Shown(id.clone())], (60, 20));
        // Rendered at the cell's width (60 columns of 8 px), 1000 px tall: 63 rows of 16 px.
        let held = |width| gfx::Held {
            stamp: (20, 0, String::new()),
            page: Some(gfx::PageState {
                cut: false,
                cut_said: false,
                width,
                file: None,
                looked: Instant::now(),
                scroll: gfx::PageScroll::Rows(0),
                pdf: None,
            }),
            pic: gfx::Pic::Ready {
                img: 7,
                px: (480, 1000),
                png: vec![],
                epoch: app.gfx.epoch(),
            },
        };
        let h = held(480);
        app.pics.insert(gfx::MediaKey::Shown(id.clone()), h);
        let crop = |app: &mut App| {
            app.want_pics.clear();
            let at = app.picture_in(cell, &d, r).unwrap();
            let (_, img, placed, crop) = app.want_pics[0];
            assert_eq!((img, placed), (7, at));
            (at.height, crop.unwrap())
        };
        assert_eq!(
            crop(&mut app),
            (
                20,
                gfx::Crop {
                    x: 0,
                    y: 0,
                    w: 480,
                    h: 320
                }
            )
        );
        assert!(app.scroll_page(cell, gfx::Scroll::Rows(3)));
        assert_eq!(crop(&mut app).1.y, 48);
        assert!(app.scroll_page(cell, gfx::Scroll::Pages(1)));
        assert_eq!(crop(&mut app).1.y, (3 + 19) * 16);
        assert!(app.scroll_page(cell, gfx::Scroll::Bottom));
        assert_eq!(
            crop(&mut app),
            (
                20,
                gfx::Crop {
                    x: 0,
                    y: 43 * 16,
                    w: 480,
                    h: 312
                }
            )
        );
        assert!(app.scroll_page(cell, gfx::Scroll::Rows(50)));
        assert_eq!(crop(&mut app).1.y, 43 * 16, "never past the end");
        assert!(app.scroll_page(cell, gfx::Scroll::Top));
        assert!(app.scroll_page(cell, gfx::Scroll::Rows(-5)));
        assert_eq!(crop(&mut app).1.y, 0, "never before the start");
        // A placement with a crop is sent with the source rectangle, and moving the window places again.
        assert!(app.gfx.sync(&app.want_pics.clone()));
        let sent = String::from_utf8_lossy(app.gfx.capture.as_ref().unwrap()).into_owned();
        assert!(
            sent.contains("a=p,i=7,p=") && sent.contains(",x=0,y=0,w=480,h=320,c=60,r=20,"),
            "{sent}"
        );
        app.scroll_page(cell, gfx::Scroll::Rows(1));
        let (_, crop1) = crop(&mut app);
        assert!(app.gfx.sync(&app.want_pics.clone()));
        let sent = String::from_utf8_lossy(app.gfx.capture.as_ref().unwrap()).into_owned();
        assert!(
            sent.contains(&format!("x=0,y={},w=480,h=320,", crop1.y)),
            "{sent}"
        );
        // The cell is narrower now: the picture was made for 480 px, so the card until it is made again.
        assert_eq!(app.picture_in(cell, &d, Rect::new(0, 0, 50, 20)), Err(None));
        // A page of another computer, a terminal without graphics, and a card that is no page.
        let far = DocRow {
            machine: "m".into(),
            ..d.clone()
        };
        assert!(
            matches!(app.picture_in(cell, &far, r), Err(Some(why)) if why.contains("another computer"))
        );
        app.gfx.caps.graphics_kitty = false;
        assert!(
            matches!(app.picture_in(cell, &d, r), Err(Some(why)) if why.contains("no graphics"))
        );
        app.pics.clear();
        assert!(
            !app.scroll_page(cell, gfx::Scroll::Top),
            "nothing drawn, nothing to scroll"
        );
    }
    #[test]
    fn a_page_is_rendered_again_for_a_changed_file_or_a_new_width_and_not_otherwise() {
        let mut app = app_with(&["p-main"]);
        app.gfx.cell = (8, 16);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("p.html");
        page::write_at(&file, "one", 0);
        let path = file.to_str().unwrap();
        let id = Id::new("", "pg");
        app.page_area
            .insert(gfx::MediaKey::Shown(id.clone()), (60, 20));
        let look = |app: &mut App, due: bool| {
            // A file is looked at every LOOK; a test makes it due or not.
            let at = Instant::now();
            app.pics
                .get_mut(&gfx::MediaKey::Shown(id.clone()))
                .unwrap()
                .page
                .as_mut()
                .unwrap()
                .looked = if due { at - page::LOOK } else { at };
            app.page_changed(&gfx::MediaKey::Shown(id.clone()), path)
        };
        app.pics.insert(
            gfx::MediaKey::Shown(id.clone()),
            gfx::Held {
                stamp: (1, 3, String::new()),
                page: Some(gfx::PageState {
                    cut: false,
                    cut_said: false,
                    width: 480,
                    file: page::file_stamp(path),
                    looked: Instant::now(),
                    scroll: gfx::PageScroll::Rows(0),
                    pdf: None,
                }),
                pic: gfx::Pic::Ready {
                    img: 1,
                    px: (480, 320),
                    png: vec![],
                    epoch: app.gfx.epoch(),
                },
            },
        );
        // Settled by waiting out the clear that a new App starts with.
        std::thread::sleep(Duration::from_millis(300));
        assert!(!look(&mut app, true), "nothing changed");
        page::write_at(&file, "two", 1);
        assert!(!look(&mut app, false), "not looked at yet");
        assert!(
            look(&mut app, true),
            "the file changed (same size, later time)"
        );
        // The cell is wider: the render is for another width.
        app.page_area
            .insert(gfx::MediaKey::Shown(id.clone()), (80, 20));
        assert!(look(&mut app, false));
        // A page that failed is tried again for a changed file, not for a width.
        let held = app.pics.get_mut(&gfx::MediaKey::Shown(id.clone())).unwrap();
        held.pic = gfx::Pic::Failed("no".into());
        held.page.as_mut().unwrap().file = page::file_stamp(path);
        app.page_area
            .insert(gfx::MediaKey::Shown(id.clone()), (90, 20));
        assert!(!look(&mut app, true));
        page::write_at(&file, "three", 2);
        assert!(look(&mut app, true));
    }
    #[test]
    fn the_rest_of_a_click_is_never_typed_into_the_form_its_press_opened() {
        let (_d, core) = idle_core();
        let mut app = app_with(&[]);
        app.project_form();
        let mouse = |kind| {
            Event::Mouse(MouseEvent {
                kind,
                column: 74,
                row: 16,
                modifiers: KeyModifiers::NONE,
            })
        };
        // The release, a move and a drag that come after the press that opened the form.
        for kind in [
            MouseEventKind::Up(MouseButton::Left),
            MouseEventKind::Moved,
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Right),
        ] {
            app.handle(&core, mouse(kind));
        }
        let Some(Modal::Form(f)) = &app.modal else {
            panic!("the form closed");
        };
        assert!(f.fields.iter().all(|x| x.value.is_empty()), "nothing typed");
        // A key is still typed.
        app.handle(
            &core,
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
        );
        let Some(Modal::Form(f)) = &app.modal else {
            panic!("the form closed");
        };
        assert_eq!(f.fields[0].value, "a");
    }
    #[test]
    fn keyboard_modes_require_a_reply_and_a_successful_write() {
        let mut app = app_with(&["a"]);
        app.settle_tabs(&p());
        app.prefix = true;
        let mut out = vec![];
        app.sync_keyboard(&mut out);
        assert!(
            out.is_empty(),
            "no protocol commands without a support reply"
        );
        assert!(!app.kitty);

        app.keyboard_supported = true;
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        app.sync_keyboard(&mut Closed);
        assert!(!app.kitty, "a failed push does not own a stack entry");
        app.sync_keyboard(&mut out);
        assert_eq!(out, b"\x1b[>11u");
        assert!(app.kitty);
        app.prefix = false;
        app.sync_keyboard(&mut out);
        assert_eq!(out, b"\x1b[>11u\x1b[<1u");
        assert!(!app.kitty);
        assert!(!KEYBOARD_PUSHED.load(Ordering::Relaxed));
    }
    #[test]
    fn korean_letters_are_commands_by_key_position_and_text_where_keys_are_text() {
        let mut app = app_with(&["a"]);
        app.open_agent(&a_id("a"));
        app.docs = vec![doc_row("d1", "a", false)];
        let core = idle_core().1;
        let open = |app: &mut App| {
            app.open_doc(&core, &Id::new("", "d1"));
            let cell = app.doc_cell_of(&Id::new("", "d1")).unwrap();
            app.panes.get_mut(&cell).unwrap().inner = Rect::new(0, 2, 80, 20);
            app.apply_doc(
                cell,
                Ok(
                    json!({"ok": true, "text": "# Plan\n", "stamp": "s", "path": "/x/d1.md",
                    "title": "d1", "project": "p", "threads": []}),
                ),
            );
            app.goto_cell(cell);
            cell
        };
        let ko = |c: char, kind: KeyEventKind| {
            Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char(c),
                KeyModifiers::NONE,
                kind,
            ))
        };
        let typed = |app: &App| {
            app.typed
                .as_ref()
                .map(|t| t.keys.iter().map(|(_, k)| k.clone()).collect::<String>())
                .unwrap_or_default()
        };
        // A committed letter: ㅂ is q on its key, and q closes the reader.
        open(&mut app);
        assert!(app.keys_are_commands());
        app.handle(&core, ko('ㅂ', KeyEventKind::Press));
        assert!(
            app.doc_cell_of(&Id::new("", "d1")).is_none(),
            "ㅂ closed the reader"
        );
        // In the agent's cell a key is text: Hangul goes to the program as it is.
        assert!(!app.keys_are_commands());
        app.handle(&core, ko('한', KeyEventKind::Press));
        assert_eq!(typed(&app), "한");
        // A Linux input method sends ㅂ with the Escape that ended it: the agent gets no Escape.
        app.typed = None;
        open(&mut app);
        app.handle(&core, ko('ㅂ', KeyEventKind::Press));
        app.handle(&core, Event::Key(key_of(KeyCode::Esc)));
        assert_eq!(typed(&app), "");
        app.handle(&core, Event::Key(key_of(KeyCode::Esc)));
        assert_eq!(typed(&app), "Escape", "a later Escape is the person's");
        app.typed = None;
        // The keyboard protocol: the input method ate the press, the release is the key.
        open(&mut app);
        app.kitty = true;
        app.handle(&core, ko('ㅂ', KeyEventKind::Release));
        assert!(
            app.doc_cell_of(&Id::new("", "d1")).is_none(),
            "the release closed the reader"
        );
        // The letter the method still held comes with the next key and is not typed.
        app.kitty = false;
        app.handle(&core, ko('ㅂ', KeyEventKind::Press));
        app.handle(&core, ko('ㅎ', KeyEventKind::Press));
        assert_eq!(typed(&app), "ㅎ");
        app.typed = None;
        // A key whose press came acts once: its release is only the end of it.
        let cell = open(&mut app);
        app.kitty = true;
        app.handle(&core, ko('ㅅ', KeyEventKind::Press));
        let listed = app.reader_in(cell).unwrap().side_list();
        app.handle(&core, ko('ㅅ', KeyEventKind::Release));
        assert_eq!(app.reader_in(cell).unwrap().side_list(), listed, "t once");
        // A release where keys are text is nothing; so are the modifier keys alone.
        app.handle(&core, ko('/', KeyEventKind::Press));
        assert!(!app.keys_are_commands(), "the search box takes text");
        app.handle(&core, ko('ㅂ', KeyEventKind::Release));
        assert_eq!(app.doc_cell_of(&Id::new("", "d1")), Some(cell));
        app.handle(
            &core,
            Event::Key(KeyEvent::new(
                KeyCode::Modifier(crossterm::event::ModifierKeyCode::LeftShift),
                KeyModifiers::SHIFT,
            )),
        );
        assert_eq!(app.doc_cell_of(&Id::new("", "d1")), Some(cell));
        // A confirmation answers ㅛ as y and ㅜ as n; a rename box keeps Hangul as the name.
        app.kitty = false;
        app.confirm_stop(&a_id("a"));
        app.handle(&core, ko('ㅜ', KeyEventKind::Press));
        assert!(app.modal.is_none(), "ㅜ is n");
        app.rename_modal(0);
        assert!(!app.keys_are_commands());
        for c in "ㅂ한".chars() {
            app.handle(&core, ko(c, KeyEventKind::Press));
        }
        let Some(Modal::Rename { text, .. }) = &app.modal else {
            panic!("the rename box closed");
        };
        assert_eq!(text, "ㅂ한");
        // After the prefix a letter is a shortcut: ctrl+b then ㅋ is ctrl+b z.
        app.modal = None;
        app.handle(
            &core,
            Event::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        );
        assert!(app.keys_are_commands());
        assert_eq!(
            app.keys.action(
                true,
                &keys::by_position(KeyEvent::new(KeyCode::Char('ㅋ'), KeyModifiers::NONE))
            ),
            Some(Action::Zoom)
        );
    }
    /// A Core on nothing: documents the app draws never reach it.
    pub(super) fn idle_core() -> (tempfile::TempDir, Core) {
        let d = tempfile::tempdir().unwrap();
        let c = Core::new(d.path().join("s"), "tmux".into()).unwrap();
        (d, c)
    }
    pub(super) fn doc_row(id: &str, by: &str, new: bool) -> DocRow {
        DocRow {
            machine: String::new(),
            id: id.into(),
            project: "p".into(),
            title: format!("Doc {id}"),
            by: Some(by.into()),
            new,
            shown: crate::now(),
            open: None,
            open_seq: 0,
            native: true,
            kind: "document".into(),
            path: String::new(),
            versions: 1,
            size: 0,
            rev: String::new(),
            done: false,
            drawn_there: false,
        }
    }
    fn viewer_of(id: &str) -> Agent {
        Agent {
            name: crate::docs::viewer_name(id),
            viewer: true,
            main: Some(false),
            main_target: None,
            cwd: String::new(),
            ..agent("x", "idle")
        }
    }
    #[test]
    fn the_main_is_first_among_its_projects_agents() {
        let mut app = app_with(&["env-a", "env-b", "ops"]);
        app.machines[0].projects = vec![("p".into(), "/".into())];
        app.agents[2].main = Some(true);
        let agents: Vec<_> = app
            .side_rows()
            .into_iter()
            .filter_map(|r| match r {
                SideRow::Agent(a) => Some(a.name),
                _ => None,
            })
            .collect();
        assert_eq!(agents, ["ops", "env-a", "env-b"]);
    }
    #[test]
    fn documents_list_after_the_agents_and_readers_are_not_agents() {
        let mut app = app_with(&["a", "b"]);
        app.machines[0].projects = vec![("p".into(), "/".into())];
        app.agents.push(viewer_of("d1"));
        app.docs = vec![doc_row("d1", "a", true), doc_row("d2", "b", true)];
        let rows = app.side_rows();
        let at = |r: &SideRow| rows.iter().position(|x| x == r).unwrap();
        let (b, d1, d2) = (
            at(&SideRow::Agent(a_id("b"))),
            at(&SideRow::Doc(Id::new("", "d1"))),
            at(&SideRow::Doc(Id::new("", "d2"))),
        );
        assert!(b < d1 && d1 < d2, "agents, then documents");
        assert!(
            !rows
                .iter()
                .any(|r| matches!(r, SideRow::Agent(i) if i.name.starts_with("doc-")))
        );
        assert_eq!(
            app.project_agents(&Id::new("", "p")).len(),
            2,
            "no tab for a reader"
        );
    }
    fn listed_docs(app: &App) -> Vec<String> {
        app.side_rows()
            .iter()
            .filter_map(|r| match r {
                SideRow::Doc(i) => Some(i.name.clone()),
                _ => None,
            })
            .collect()
    }
    #[test]
    fn the_sidebar_lists_unread_documents_and_those_a_cell_shows_and_a_read_one_leaves_with_its_cell()
     {
        let mut app = app_with(&["a"]);
        app.machines[0].projects = vec![("p".into(), "/".into())];
        // Twenty older read documents are not listed; the latest unread one is.
        let shown = crate::now() - 1;
        app.docs = std::iter::once(doc_row("n", "a", true))
            .chain((0..20).map(|i| DocRow {
                shown,
                ..doc_row(&format!("r{i}"), "a", false)
            }))
            .collect();
        assert_eq!(listed_docs(&app), ["n"]);
        // Opened in a cell: listed while the cell shows it, in any tab.
        app.open_agent(&a_id("a"));
        let cell = app.split(Dir::Right).unwrap();
        let row = app.docs[3].clone();
        app.put_doc(cell, &row);
        assert_eq!(listed_docs(&app), ["n", "r2"]);
        let other = app.new_pane(None);
        app.tabs
            .get_mut(&p())
            .unwrap()
            .insert_tab(1, "tab 1", other);
        app.activate_tab(1);
        assert_eq!(
            listed_docs(&app),
            ["n", "r2"],
            "a cell in another tab counts"
        );
        app.activate_tab(0);
        app.close_pane(cell);
        assert_eq!(listed_docs(&app), ["n"]);
    }
    #[test]
    fn sidebar_latest_document_is_scoped_to_machine_project_and_author() {
        let candidate = doc_row("older", "a", true);
        for (machine, project, by, listed) in [
            ("", "p", "a", false),
            ("other", "p", "a", true),
            ("", "other", "a", true),
            ("", "p", "other", true),
        ] {
            let newer = DocRow {
                machine: machine.into(),
                project: project.into(),
                shown: candidate.shown + 1,
                ..doc_row("newer-read", by, false)
            };
            assert_eq!(
                unread_in_sidebar(0, &[candidate.clone(), newer], candidate.shown + 1),
                listed,
                "{machine}/{project}/{by}"
            );
        }
    }
    #[test]
    fn a_document_an_agent_retires_loses_its_cell_but_not_the_one_in_use_or_in_a_pinned_tab() {
        let mut app = app_with(&["a"]);
        app.machines[0].projects = vec![("p".into(), "/".into())];
        let rows: Vec<DocRow> = ["d1", "d2", "d3"]
            .iter()
            .map(|i| doc_row(i, "a", false))
            .collect();
        app.docs = rows.clone();
        app.open_agent(&a_id("a"));
        let mut cells = vec![];
        for r in &rows {
            let cell = app.split(Dir::Right).unwrap();
            app.put_doc(cell, r);
            cells.push(cell);
        }
        // The person is in d3's cell. All three are retired from the list.
        assert_eq!(app.focused(), cells[2]);
        app.docs.clear();
        app.done_docs = rows
            .iter()
            .cloned()
            .map(|d| DocRow { done: true, ..d })
            .collect();
        app.close_retired(&rows);
        let shown = |app: &App, d: &str| app.doc_in_cell(&Id::new("", d));
        assert_eq!(
            (shown(&app, "d1"), shown(&app, "d2"), shown(&app, "d3")),
            (false, false, true),
            "only the cell in use stays"
        );
        // A pinned tab is not changed either.
        let mut app = app_with(&["a"]);
        app.machines[0].projects = vec![("p".into(), "/".into())];
        app.docs = vec![rows[0].clone()];
        app.open_agent(&a_id("a"));
        let cell = app.split(Dir::Right).unwrap();
        app.put_doc(cell, &rows[0]);
        app.goto_cell(app.cell_of(&a_id("a")).unwrap().2);
        app.toggle_pin(0);
        app.docs.clear();
        app.done_docs = vec![DocRow {
            done: true,
            ..rows[0].clone()
        }];
        app.close_retired(&rows[..1]);
        assert!(app.doc_in_cell(&Id::new("", "d1")));
        // A document that is still listed, or was not listed before, loses nothing.
        let mut app = app_with(&["a"]);
        app.docs = vec![rows[1].clone()];
        app.open_agent(&a_id("a"));
        let cell = app.split(Dir::Right).unwrap();
        app.put_doc(cell, &rows[1]);
        app.goto_cell(app.cell_of(&a_id("a")).unwrap().2);
        app.close_retired(&rows[1..2]);
        assert!(app.doc_in_cell(&Id::new("", "d2")));
    }
    #[test]
    fn an_arriving_document_moves_nothing_and_opening_it_takes_a_cell_of_its_own() {
        let mut app = app_with(&["a", "b"]);
        app.open_agent(&a_id("a"));
        app.split(Dir::Right);
        app.open_agent(&a_id("b"));
        app.focus_index(0);
        let before = (in_cells(&app), app.tree().focus, app.panes.len());
        // The list answer brings a new document (this computer was already watched).
        let answer = json!({"sessions": [
                {"name": "a", "project": "p", "status": "idle"},
                {"name": "b", "project": "p", "status": "idle"}],
            "projects": [{"name": "p", "root": "/"}], "connected": true,
            "docs": [{"id": "d1", "project": "p", "title": "Plan", "by": "a", "new": true, "shown": 1}]});
        app.apply(Update::from_list("", Ok(answer)));
        assert_eq!(app.docs.len(), 1);
        assert_eq!(
            (in_cells(&app), app.tree().focus, app.panes.len()),
            before,
            "nothing opened, no focus moved"
        );
        // Only the person's click opens it: in a cell of its own, with the keyboard in it. The
        // cells that were in use stay as they are.
        let doc = app.docs[0].clone();
        app.open_doc(&idle_core().1, &Id::new(&doc.machine, &doc.id));
        let cells = in_cells(&app);
        assert!(
            cells.contains(&name("a"))
                && cells.contains(&name("b"))
                && cells.contains(&name("doc:d1"))
        );
        assert_eq!(cells.len(), 3);
        assert_eq!(app.focused(), app.doc_cell_of(&Id::new("", "d1")).unwrap());
        assert!(!app.docs[0].new, "opening marks it read");
        // A second click finds the open cell instead of starting another.
        app.focus_index(0);
        app.open_doc(&idle_core().1, &Id::new("", "d1"));
        assert_eq!(in_cells(&app).len(), 3);
        assert_eq!(app.focused(), app.doc_cell_of(&Id::new("", "d1")).unwrap());
        // Closing the cell drops the document from the cells, and nothing else; no process is
        // left to end.
        app.close_cell();
        assert_eq!(in_cells(&app).len(), 2);
        assert!(app.ending.is_empty());
    }
    fn ask(id: &str, by: &str, way: &str, seq: u64) -> Value {
        json!({"id": id, "project": "p", "title": format!("Doc {id}"), "by": by, "new": true,
            "shown": seq, "open": way, "open_seq": seq})
    }
    fn list_with(docs: Vec<Value>) -> Update {
        Update::from_list(
            "",
            Ok(
                json!({"sessions": [], "projects": [{"name": "p", "root": "/"}],
                "connected": true, "docs": docs}),
            ),
        )
    }
    #[test]
    fn a_wrapper_status_from_the_shared_list_changes_the_sidebar_mark() {
        use ratatui::backend::TestBackend;
        let argv = vec!["claude-on".into(), "route".into()];
        let harness = crate::session::harness(&argv);
        let mut app = app_with(&[]);
        for (screen, status, symbol, color) in [
            (
                "✻ Thinking…\n────\n❯ \n────\n",
                "working",
                "●",
                app.pal.cyan,
            ),
            ("────\n❯ \n────\n", "idle", "●", app.pal.accent),
            (
                "Do you want to proceed?\n❯ 1. Yes\n  2. No\n",
                "blocked",
                "!",
                app.pal.danger,
            ),
        ] {
            assert_eq!(crate::session::screen_status(harness, screen, ""), status);
            app.apply(Update::from_list("", Ok(json!({"connected":true,
                "projects":[{"name":"p", "root":"/"}],
                "sessions":[{"name":"wrapped", "project":"p", "status":status, "harness":harness}]
            }))));
            let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
            term.draw(|f| app.render(f)).unwrap();
            let b = term.backend().buffer();
            let row = (0..30)
                .find(|&y| {
                    (0..40)
                        .map(|x| b[(x, y)].symbol())
                        .collect::<String>()
                        .contains("wrapped")
                })
                .expect("wrapper session in the sidebar");
            assert!(
                (0..40).any(|x| b[(x, row)].symbol() == symbol && b[(x, row)].fg == color),
                "{status}: sidebar mark"
            );
        }
    }
    #[test]
    fn an_ask_to_open_is_acted_on_once_and_not_for_what_was_there_at_start() {
        let mut app = app_with(&["a"]);
        app.machines[0].loaded = false;
        // First sight of the computer: the shows from before open nothing.
        app.apply(list_with(vec![ask("d0", "a", "beside", 1)]));
        assert!(app.asked.is_empty());
        // The same list again, and a document that was not asked: nothing.
        app.apply(list_with(vec![ask("d0", "a", "beside", 1)]));
        assert!(app.asked.is_empty());
        // A new show, then a second show of the same file (the sequence grew).
        app.apply(list_with(vec![
            ask("d0", "a", "beside", 1),
            ask("d1", "a", "tab", 1),
        ]));
        assert_eq!(
            app.asked.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(),
            ["d1"]
        );
        app.asked.clear();
        app.apply(list_with(vec![
            ask("d0", "a", "beside", 2),
            ask("d1", "a", "tab", 1),
        ]));
        assert_eq!(
            app.asked
                .iter()
                .map(|d| (d.id.as_str(), d.open_seq))
                .collect::<Vec<_>>(),
            [("d0", 2)]
        );
        // Reading the same answer again asks nothing more.
        app.asked.clear();
        app.apply(list_with(vec![
            ask("d0", "a", "beside", 2),
            ask("d1", "a", "tab", 1),
        ]));
        assert!(app.asked.is_empty());
    }
    #[test]
    fn a_document_beside_an_agent_moves_no_focus_and_the_next_one_takes_its_cell() {
        let mut app = app_with(&["a", "b"]);
        app.open_agent(&a_id("a"));
        app.split(Dir::Right);
        app.show_here(&a_id("b"));
        app.focus_index(1);
        app.in_sidebar = true;
        app.side_sel = 3;
        let d1 = DocRow {
            open: Some("beside".into()),
            open_seq: 1,
            ..doc_row("d1", "a", true)
        };
        app.docs = vec![d1.clone()];
        assert!(app.can_open_beside(&d1));
        app.beside_opened(&d1);
        assert_eq!(
            in_cells(&app),
            [name("a"), name("doc:d1"), name("b")],
            "next to a's cell"
        );
        assert_eq!(
            app.current().map(|x| x.name.clone()),
            Some("b".to_string()),
            "focus stayed"
        );
        assert_eq!(
            (app.in_sidebar, app.side_sel),
            (true, 3),
            "the sidebar stayed"
        );
        assert!(app.docs[0].new, "still unread");
        // A second document of the same agent takes that cell.
        let d2 = DocRow {
            open: Some("beside".into()),
            open_seq: 1,
            ..doc_row("d2", "a", true)
        };
        app.docs.push(d2.clone());
        app.beside_opened(&d2);
        assert_eq!(in_cells(&app), [name("a"), name("doc:d2"), name("b")]);
        // Looking at its cell reads it.
        app.focus_pane(app.doc_cell_of(&Id::new("", "d2")).unwrap());
        assert_eq!(app.reads, [Id::new("", "d2")]);
    }
    #[test]
    fn beside_needs_the_agent_in_a_cell_and_a_full_or_pinned_tab_never_costs_the_focused_cell() {
        let mut app = app_with(&["a", "b", "w1", "w2", "w3"]);
        app.open_agent(&a_id("a"));
        let d = DocRow {
            open: Some("beside".into()),
            open_seq: 1,
            ..doc_row("d1", "b", true)
        };
        assert!(!app.can_open_beside(&d), "b is in no cell");
        let tab = DocRow {
            open: Some("tab".into()),
            ..doc_row("d2", "a", true)
        };
        assert!(!app.can_open_beside(&tab), "a tab is never a cell");
        let by_a = DocRow {
            open: Some("beside".into()),
            ..doc_row("d3", "a", true)
        };
        assert!(app.can_open_beside(&by_a));
        // The tab is full of workers and the main's own cell is focused: the oldest worker
        // goes to a workers tab to make room, the focused cell stays.
        for w in ["w1", "w2", "w3"] {
            app.open_agent(&a_id(w));
        }
        assert_eq!(in_cells(&app).len(), 4);
        app.focus_pane(app.cell_of(&a_id("a")).unwrap().2);
        app.docs = vec![by_a.clone()];
        app.beside_opened(&by_a);
        let cells = in_cells(&app);
        assert!(
            cells.contains(&name("a")) && cells.contains(&name("doc:d3")),
            "{cells:?}"
        );
        assert!(
            !cells.contains(&name("w1")),
            "the oldest worker moved: {cells:?}"
        );
        assert_eq!(app.focused(), app.cell_of(&a_id("a")).unwrap().2);
        let tabs = app.tabs().unwrap();
        assert_eq!(tabs.list.len(), 2);
        assert_eq!(tabs.list[1].name, "workers 1");
        assert!(
            app.cell_of(&a_id("w1")).is_some(),
            "still shown, in the workers tab"
        );
        // A pinned tab is not touched: the document gets a tab of its own.
        app.tabs.get_mut(&Id::new("", "p")).unwrap().list[0].pinned = true;
        let d4 = DocRow {
            open: Some("beside".into()),
            ..doc_row("d4", "a", true)
        };
        app.docs.push(d4.clone());
        let before = in_cells(&app);
        app.beside_opened(&d4);
        assert_eq!(in_cells(&app), before, "the pinned tab is as it was");
        assert_eq!(app.tabs().unwrap().list.len(), 3);
        assert!(app.doc_cell_of(&Id::new("", "d4")).is_some());
    }
    #[test]
    fn the_x_and_the_menu_close_a_cell_and_end_a_reader() {
        let mut app = app_with(&["a", "b"]);
        app.open_agent(&a_id("a"));
        app.split(Dir::Right);
        app.show_here(&a_id("b"));
        let b_cell = app.focused();
        app.close_pane(b_cell);
        assert_eq!(in_cells(&app), [name("a")]);
        app.close_pane(app.focused());
        assert_eq!(in_cells(&app).len(), 1, "the last cell stays");
        // A document's cell: closing it takes the document off the screen and nothing else.
        app.docs = vec![doc_row("d1", "a", false)];
        app.open_doc(&idle_core().1, &Id::new("", "d1"));
        let cell = app.doc_cell_of(&Id::new("", "d1")).unwrap();
        app.close_pane(cell);
        assert!(app.ending.is_empty());
        assert_eq!(in_cells(&app), [name("a")]);
    }
    #[test]
    fn reader_experience_agent_show_starts_with_content_at_every_width() {
        for width in [40, 60, 90, 120, 180] {
            let mut app = app_with(&["a"]);
            app.docs = vec![doc_row("d1", "a", false)];
            app.open_doc(&idle_core().1, &Id::new("", "d1"));
            let cell = app.doc_cell_of(&Id::new("", "d1")).unwrap();
            app.panes.get_mut(&cell).unwrap().inner = Rect::new(0, 2, width, 20);
            app.apply_doc(
                cell,
                Ok(json!({"ok": true, "text": "# Intended document\n",
                "path": "/fixture/original.md", "title": "Original", "threads": []})),
            );
            app.refresh_shown(cell);
            let reader = app.reader_in(cell).unwrap();
            assert_eq!(reader.side_list(), None, "agent show at width {width}");
            assert!(reader.draw().join("\n").contains("Intended document"));
        }
    }

    #[test]
    fn reader_experience_documents_click_reopens_a_previously_hidden_list() {
        let mut app = app_with(&["a"]);
        app.docs = vec![doc_row("d1", "a", false)];
        app.open_documents(&p());
        let cell = app.focused();
        app.ensure_listing_reader(cell, 60, 20);
        app.refresh_shown(cell);
        assert_eq!(
            app.reader_in(cell).unwrap().side_list(),
            Some(mdv::view::List::Shown)
        );
        app.reader_in(cell).unwrap().show_shown(false);
        app.open_documents(&p());
        assert_eq!(app.focused(), cell);
        assert_eq!(
            app.reader_in(cell).unwrap().side_list(),
            Some(mdv::view::List::Shown),
            "asking for Documents again must open its list immediately"
        );
    }

    #[test]
    fn reader_experience_choosing_original_after_browsing_restores_its_source_and_place() {
        let (_state, core) = idle_core();
        let files = tempfile::tempdir().unwrap();
        let other = files.path().join("other.md");
        std::fs::write(&other, "# Other file\n").unwrap();
        let mut app = app_with(&["a"]);
        let original = doc_row("d1", "a", false);
        app.docs = vec![original.clone()];
        app.open_doc(&core, &Id::new("", "d1"));
        let cell = app.doc_cell_of(&Id::new("", "d1")).unwrap();
        app.goto_cell(cell);
        app.panes.get_mut(&cell).unwrap().inner = Rect::new(0, 2, 60, 20);
        let text = "Original paragraph.\n\n".repeat(80);
        app.apply_doc(
            cell,
            Ok(
                json!({"ok": true, "text": text, "path": "/fixture/original.md",
            "title": "Original", "project": "p", "threads": []}),
            ),
        );
        let r = app.reader_in(cell).unwrap();
        r.key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        let at = r.position();
        r.set_folder(files.path().to_path_buf());
        r.show_folders(true);
        r.side_select(1);
        app.doc_key(&core, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            app.panes[&cell]
                .doc
                .as_ref()
                .unwrap()
                .browsed_path()
                .and_then(|p| p.to_str()),
            other.to_str()
        );
        app.apply_doc(
            cell,
            Ok(json!({"ok": true, "text": "# Other file\n", "path": other,
            "title": "Other", "project": "p", "threads": []})),
        );
        app.shown_effect(&core, cell, mdv::view::ShownAct::Open, 0);
        let dc = app.panes[&cell].doc.as_ref().unwrap();
        assert!(!dc.browsing(), "choosing the original must leave browsing");
        let r = app.reader_in(cell).unwrap();
        assert_eq!(
            r.source_path(),
            std::path::Path::new("/fixture/original.md")
        );
        assert_eq!(r.position(), at);
    }

    #[test]
    fn the_folder_list_starts_closed_and_the_persons_choice_is_kept_per_document() {
        let mut app = app_with(&["a"]);
        app.docs = vec![doc_row("d1", "a", false), doc_row("d2", "a", false)];
        let core = idle_core().1;
        let text = |name: &str| {
            json!({"ok": true, "text": "# Plan\n", "stamp": "s", "path": format!("/x/{name}.md"),
                "title": name, "project": "p", "threads": []})
        };
        let shown = |app: &mut App, cell: u32| app.reader_in(cell).unwrap().side_list();
        // Agent-presented content starts without navigation at either width.
        app.open_doc(&core, &Id::new("", "d1"));
        let wide = app.doc_cell_of(&Id::new("", "d1")).unwrap();
        app.panes.get_mut(&wide).unwrap().inner = Rect::new(0, 2, 120, 20);
        app.apply_doc(wide, Ok(text("one")));
        assert_eq!(shown(&mut app, wide), None);
        app.open_doc(&core, &Id::new("", "d2"));
        let narrow = app.doc_cell_of(&Id::new("", "d2")).unwrap();
        app.panes.get_mut(&narrow).unwrap().inner = Rect::new(0, 2, 60, 20);
        app.apply_doc(narrow, Ok(text("two")));
        assert_eq!(shown(&mut app, narrow), None);
        // The person's key wins, is kept for that document and goes to the device view only.
        app.goto_cell(wide);
        app.doc_key(&core, KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE));
        assert_eq!(shown(&mut app, wide), Some(mdv::view::List::Files));
        app.doc_key(&core, KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE));
        assert_eq!(shown(&mut app, wide), None);
        assert_eq!(app.view_json()["folders"], json!([["", "d1", false]]));
        assert!(
            !format!("{:?}", app.tabs_json()).contains("folders"),
            "not in the shared layout"
        );
        // A resize does not undo it; reopening the document in another cell finds it.
        app.panes.get_mut(&wide).unwrap().inner = Rect::new(0, 2, 150, 20);
        app.apply_doc(wide, Ok(json!({"unchanged": true, "stamp": "s"})));
        assert_eq!(shown(&mut app, wide), None);
        app.close_pane(wide);
        app.open_doc(&core, &Id::new("", "d1"));
        let again = app.doc_cell_of(&Id::new("", "d1")).unwrap();
        app.panes.get_mut(&again).unwrap().inner = Rect::new(0, 2, 120, 20);
        app.apply_doc(again, Ok(text("one")));
        assert_eq!(
            shown(&mut app, again),
            None,
            "the choice is remembered for the document"
        );
    }
    #[test]
    fn an_explicit_project_list_selects_the_open_document_and_opens_another_here() {
        let mut app = app_with(&["a"]);
        app.docs = ["d1", "d2", "d3"]
            .iter()
            .map(|i| doc_row(i, "a", false))
            .collect();
        app.open_doc(&idle_core().1, &Id::new("", "d2"));
        let cell = app.doc_cell_of(&Id::new("", "d2")).unwrap();
        app.panes.get_mut(&cell).unwrap().inner = Rect::new(0, 2, 120, 20);
        app.apply_doc(
            cell,
            Ok(
                json!({"ok": true, "text": "# Two\n", "stamp": "s", "path": "/x/two.md",
                "title": "Two", "project": "p", "threads": []}),
            ),
        );
        app.refresh_shown(cell);
        let r = app.reader_in(cell).unwrap();
        assert_eq!(r.side_list(), None);
        r.show_shown(true);
        assert_eq!(r.side_list(), Some(mdv::view::List::Shown));
        assert_eq!(
            r.shown_cursor(),
            1,
            "the cursor starts on the open document's row"
        );
        let rows = r.draw().join("\n");
        assert!(rows.contains("Doc d1") && rows.contains("Doc d3"), "{rows}");
        // A row picked in the list opens in this cell.
        let core = idle_core().1;
        app.shown_effect(&core, cell, mdv::view::ShownAct::Open, 2);
        assert_eq!(app.doc_cell_of(&Id::new("", "d3")), Some(cell));
        assert_eq!(
            app.doc_cell_of(&Id::new("", "d2")),
            None,
            "same cell, not a new one"
        );
    }
    #[test]
    fn a_document_cell_takes_what_the_owner_answers_and_the_theme() {
        crate::theme::set_paper_for_test(false);
        let mut app = app_with(&["a"]);
        app.docs = vec![doc_row("d1", "a", false)];
        app.open_doc(&idle_core().1, &Id::new("", "d1"));
        let cell = app.doc_cell_of(&Id::new("", "d1")).unwrap();
        app.panes.get_mut(&cell).unwrap().inner = Rect::new(0, 2, 60, 20);
        let reader = |app: &App| app.panes[&cell].doc.as_ref().unwrap().has_reader();
        // An error before any text is shown as the cell's note, and no reader exists yet.
        assert!(app.apply_doc(cell, Err(anyhow::anyhow!("the document is gone"))));
        assert!(!reader(&app));
        assert!(app.apply_doc(
            cell,
            Ok(json!({"ok": false, "error": "cannot open: a private place"}))
        ));
        assert!(!reader(&app));
        // Too big: a note with the size, no reader.
        assert!(app.apply_doc(cell, Ok(json!({"too_big": 9_000_000u64, "stamp": "s0"}))));
        assert!(!reader(&app));
        // The text opens the reader, with the questions; the same stamp changes nothing.
        let text = json!({"ok": true, "text": "# Plan\n\nOne.\n", "stamp": "s1", "path": "/x/plan.md",
            "title": "Plan", "project": "p", "threads": []});
        assert!(app.apply_doc(cell, Ok(text)));
        assert!(reader(&app));
        assert!(!app.apply_doc(cell, Ok(json!({"unchanged": true, "stamp": "s1"}))));
        // A later failure keeps the document and exposes the reason.
        assert!(app.apply_doc(cell, Err(anyhow::anyhow!("down"))));
        assert!(reader(&app));
        assert!(
            app.reader_in(cell)
                .unwrap()
                .draw()
                .join("\n")
                .contains("down")
        );
        // A theme change is carried into the reader's colours (its rows differ), not by a restart.
        let draw = |app: &App| {
            app.panes[&cell]
                .doc
                .as_ref()
                .unwrap()
                .draw_rows()
                .join("\n")
        };
        // A focused block has a coloured gutter.
        app.reader_in(cell)
            .unwrap()
            .key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let before = draw(&app);
        assert!(
            before.contains("\x1b["),
            "the focus gutter is coloured: {before:?}"
        );
        app.pal = ThemeName::Lab.palette();
        app.drive_docs_theme_only();
        assert_ne!(before, draw(&app), "the document is recoloured");
        assert!(
            before.contains("Plan") && draw(&app).contains("Plan"),
            "same text, same place"
        );
    }
    #[test]
    fn a_large_local_document_cell_uses_the_reader_source_preview() {
        let (dir, core) = idle_core();
        core.register_project("p", dir.path()).unwrap();
        let path = dir.path().join("large.md");
        std::fs::write(&path, format!("# Large\n{}", "a".repeat(1536 * 1024 - 8))).unwrap();
        let shown = core.doc_show(&path, None, None, Some("p"), None).unwrap();
        let mut app = app_with(&["a"]);
        app.docs = vec![doc_row(&shown.id, "a", false)];
        app.open_doc(&core, &Id::new("", &shown.id));
        let cell = app.doc_cell_of(&Id::new("", &shown.id)).unwrap();
        app.panes.get_mut(&cell).unwrap().inner = Rect::new(0, 2, 120, 40);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            app.drive_docs(&core);
            if app.panes[&cell].doc.as_ref().unwrap().has_reader() || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let dc = app.panes[&cell].doc.as_ref().unwrap();
        assert!(dc.has_reader(), "{}", dc.draw_rows().join("\n"));
        let rows = dc.draw_rows();
        assert_eq!(rows.len(), 40);
        assert!(rows[0].contains("Source preview: document too large; Ask off"));
        assert!(!rows.join("\n").contains("too large to show here"));
    }

    #[test]
    fn a_document_page_is_cream_in_every_theme_and_only_the_page_changes() {
        use ratatui::{Terminal, backend::TestBackend};
        let capture_path = std::env::var_os("PCTL_READER_PAPER_CAPTURE");
        let mut captures = vec![];
        let mut capture = |buffer: &ratatui::buffer::Buffer, cream, theme: ThemeName, selected| {
            if capture_path.is_some() {
                let cells: Vec<_> = buffer.content.iter().map(|cell| json!({
                    "text":cell.symbol(), "fg":format!("{:?}",cell.fg),
                    "bg":format!("{:?}",cell.bg),
                    "bold":cell.modifier.contains(ratatui::style::Modifier::BOLD),
                    "italic":cell.modifier.contains(ratatui::style::Modifier::ITALIC),
                    "underline":cell.modifier.contains(ratatui::style::Modifier::UNDERLINED),
                    "reversed":cell.modifier.contains(ratatui::style::Modifier::REVERSED)
                })).collect();
                captures.push(
                    json!({"cream":cream,"theme":theme.name(),"selected":selected,
                    "width":buffer.area.width,"height":buffer.area.height,"cells":cells}),
                );
            }
        };
        for (cream, theme) in [
            (true, ThemeName::Nebula),
            (true, ThemeName::Classic),
            (false, ThemeName::Nebula),
        ] {
            crate::theme::set_paper_for_test(cream);
            let mut app = app_with(&["a"]);
            app.pal = theme.palette();
            app.docs = vec![doc_row("d1", "a", false)];
            app.open_doc(&idle_core().1, &Id::new("", "d1"));
            let cell = app.doc_cell_of(&Id::new("", "d1")).unwrap();
            let r = Rect::new(0, 0, 40, 8);
            app.panes.get_mut(&cell).unwrap().inner = r;
            let text = json!({"ok": true, "text": include_str!("../tests/fixtures/reader-paper.md"), "stamp": "s1", "path": "/x/plan.md",
                "title": "Plan", "project": "p", "threads": []});
            assert!(app.apply_doc(cell, Ok(text)));
            let mut term = Terminal::new(TestBackend::new(40, 8)).unwrap();
            term.draw(|f| app.render_doc(f, cell, r)).unwrap();
            let buf = term.backend().buffer().clone();
            capture(&buf, cream, theme, false);
            let (bg, fg) = crate::theme::reader_colors_with(&app.pal, cream);
            // Every cell has the page's ground (inline code a tint of it); the body text has the
            // page's text colour.
            let tint = if cream {
                Color::Rgb(235, 225, 200)
            } else {
                app.pal.raised
            };
            assert!(
                (0..8).all(|y| (0..40).all(|x| buf[(x, y)].bg == bg || buf[(x, y)].bg == tint)),
                "ground, cream={cream}"
            );
            let one = (0..8)
                .find_map(|y| {
                    (0..40)
                        .find(|x| buf[(*x, y)].symbol() == "O")
                        .map(|x| (x, y))
                })
                .expect("body text");
            assert_eq!(buf[one].fg, fg, "text, cream={cream}");
            // The heading wears the page's heading colour (bold); body text does not.
            let head = (1..8)
                .find_map(|y| {
                    (0..40)
                        .find(|x| buf[(*x, y)].symbol() == "P")
                        .map(|x| (x, y))
                })
                .expect("the heading");
            if cream {
                assert_eq!(buf[head].fg, Color::Rgb(122, 62, 18), "heading colour");
                assert!(buf[head].modifier.contains(ratatui::style::Modifier::BOLD));
                // Inline runs are told apart from the body text, and still read on the page.
                let word = |w: &str| -> (u16, u16) {
                    (0..8u16)
                        .find_map(|y| {
                            let row: String = (0..40u16)
                                .map(|x| buf[(x, y)].symbol().to_string())
                                .collect();
                            row.find(w).map(|x| (x as u16, y))
                        })
                        .unwrap_or_else(|| panic!("{w} is on the page"))
                };
                use ratatui::style::Modifier as M;
                let (x, y) = word("two");
                assert!(buf[(x, y)].modifier.contains(M::BOLD), "bold is bold");
                assert_eq!(buf[(x, y)].fg, fg, "bold keeps the text colour");
                let (x, y) = word("three");
                assert!(buf[(x, y)].modifier.contains(M::ITALIC), "italic is italic");
                let (x, y) = word("four");
                assert_eq!(
                    buf[(x, y)].bg,
                    Color::Rgb(235, 225, 200),
                    "inline code is a tinted run"
                );
                assert_ne!(buf[(x, y)].bg, bg);
                let (x, y) = word("five");
                assert!(
                    buf[(x, y)].modifier.contains(M::UNDERLINED),
                    "a link is underlined"
                );
                assert_eq!(buf[(x, y)].fg, Color::Rgb(31, 90, 122), "and coloured");
                let (x, y) = word("One");
                assert!(
                    !buf[(x, y)]
                        .modifier
                        .contains(M::BOLD | M::ITALIC | M::UNDERLINED)
                );
            }
            assert_eq!(cream, bg == Color::Rgb(0xFD, 0xFB, 0xF6));
            if !cream {
                continue;
            }
            // With a block picked (its gutter, the footer, a selection's reverse video) every
            // visible character reads on the page: WCAG AA, light theme or dark.
            let ratio = |a: Color, b: Color| {
                let l = |c: Color| {
                    let Color::Rgb(r, g, b) = c else { return 0.0 };
                    let f = |v: u8| {
                        let v = f64::from(v) / 255.0;
                        if v <= 0.03928 {
                            v / 12.92
                        } else {
                            ((v + 0.055) / 1.055).powf(2.4)
                        }
                    };
                    0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b)
                };
                let (x, y) = (l(a), l(b));
                (x.max(y) + 0.05) / (x.min(y) + 0.05)
            };
            app.reader_in(cell)
                .unwrap()
                .key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
            term.draw(|f| app.render_doc(f, cell, r)).unwrap();
            let buf = term.backend().buffer().clone();
            capture(&buf, cream, theme, true);
            for y in 0..8 {
                for x in 0..40 {
                    let c = &buf[(x, y)];
                    if c.symbol().trim().is_empty() {
                        continue;
                    }
                    let (a, b) = if c.modifier.contains(ratatui::style::Modifier::REVERSED) {
                        (c.bg, c.fg)
                    } else {
                        (c.fg, c.bg)
                    };
                    assert!(
                        ratio(a, b) >= 4.5,
                        "({x},{y}) {:?} is {:.1}:1",
                        c.symbol(),
                        ratio(a, b)
                    );
                }
            }
        }
        if let Some(path) = capture_path {
            std::fs::write(path, serde_json::to_vec_pretty(&captures).unwrap()).unwrap();
        }
    }
    #[test]
    fn the_reader_style_comes_from_the_palette() {
        crate::theme::set_paper_for_test(false);
        let p = ThemeName::Nebula.palette();
        let s = doccell::style_for(&p);
        let Color::Rgb(r, g, b) = p.accent else {
            panic!("nebula's accent is a colour");
        };
        assert!(
            s.heading.contains(&format!("38;2;{r};{g};{b}")),
            "{:?}",
            s.heading
        );
        assert_ne!(
            s.quote,
            doccell::style_for(&ThemeName::Lab.palette()).quote,
            "another theme, another colour"
        );
    }
    #[test]
    fn a_document_comes_back_at_the_place_it_was_left() {
        let mut app = app_with(&["a", "b"]);
        app.docs = vec![doc_row("d1", "a", false)];
        app.split(Dir::Right);
        app.open_doc(
            &crate::Core::new(tempfile::tempdir().unwrap().path().join("s"), "tmux".into())
                .unwrap(),
            &Id::new("", "d1"),
        );
        let long: String = (0..80)
            .map(|i| format!("Paragraph {i} has some words.\n\n"))
            .collect();
        let answer = json!({"ok": true, "text": long, "stamp": "s1", "path": "/x/long.md",
            "title": "Long", "project": "p", "threads": []});
        let open = |app: &mut App| {
            let cell = app.doc_cell_of(&Id::new("", "d1")).unwrap();
            app.panes.get_mut(&cell).unwrap().inner = Rect::new(0, 2, 60, 20);
            app.apply_doc(cell, Ok(answer.clone()));
            cell
        };
        let cell = open(&mut app);
        for _ in 0..3 {
            app.reader_in(cell)
                .unwrap()
                .key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        }
        let top = app.reader_in(cell).unwrap().top();
        assert!(top > 0, "the reader scrolled");
        // Closing the cell keeps the place; the next time the document shows it is there again.
        app.close_pane(cell);
        assert!(app.doc_cell_of(&Id::new("", "d1")).is_none());
        let core =
            crate::Core::new(tempfile::tempdir().unwrap().path().join("s"), "tmux".into()).unwrap();
        app.open_doc(&core, &Id::new("", "d1"));
        let cell = open(&mut app);
        // The reader finds the row again from the text under it; on a blank row between two
        // paragraphs that is the paragraph's last row, one above.
        assert!(app.reader_in(cell).unwrap().top().abs_diff(top) <= 1);
        // A document never read starts at the top.
        app.docs.push(doc_row("d2", "a", false));
        app.split(Dir::Down);
        app.open_doc(&core, &Id::new("", "d2"));
        let c2 = app.doc_cell_of(&Id::new("", "d2")).unwrap();
        app.panes.get_mut(&c2).unwrap().inner = Rect::new(0, 2, 60, 20);
        app.apply_doc(c2, Ok(answer.clone()));
        assert_eq!(app.reader_in(c2).unwrap().top(), 0);
    }
    #[test]
    fn only_text_the_reader_opens_as_text_is_drawn_by_the_app() {
        for p in [
            "/a/b.md",
            "/a/B.MARKDOWN",
            "/a/notes.txt",
            "/a/main.rs",
            "/a/README",
            "/a/x.csv",
        ] {
            assert!(crate::docs::shows_natively(p), "{p}");
        }
        for p in [
            "/a/b.pdf",
            "/a/b.DOCX",
            "/a/b.xlsx",
            "/a/b.pptx",
            "/a/b.png",
            "/a/b.bin",
        ] {
            assert!(!crate::docs::shows_natively(p), "{p}");
        }
        let rows = docs::parse(
            "",
            &json!({"docs": [
                {"id": "a", "project": "p", "title": "A", "path": "/x/a.pdf"},
                {"id": "b", "project": "p", "title": "B", "path": "/x/b.md"},
                {"id": "c", "project": "p", "title": "C", "path": "/x/folder", "dir": true},
            ]}),
        );
        assert_eq!(
            rows.iter().map(|d| d.native).collect::<Vec<_>>(),
            [false, true, false]
        );
    }
    #[test]
    fn clicks_in_a_row_pick_a_word_then_the_row_and_an_empty_spot_asks_for_the_menu() {
        let mut app = app_with(&["a"]);
        app.open_agent(&a_id("a"));
        let cell = app.focused();
        app.panes.get_mut(&cell).unwrap().view.rows =
            term::parse_capture("ls 2026-10-16_결과_v1.md src/x.rs\n\nnext");
        let sel = |app: &App| app.sel.map(|(_, a, b)| (a, b));
        // The first click picks nothing; the second a word; the third the row; the fourth starts over.
        app.pick_in_cell(cell, (0, 5), 10, 2);
        assert_eq!(sel(&app), None);
        app.pick_in_cell(cell, (0, 5), 10, 2);
        assert_eq!(
            (sel(&app), app.picked),
            (Some(((0, 3), (0, 23))), true),
            "2026-10-16_결과_v1.md is 21 cells"
        );
        app.pick_in_cell(cell, (0, 5), 10, 2);
        assert_eq!(
            sel(&app),
            Some(((0, 0), (0, 32))),
            "the whole row, to its last cell"
        );
        app.sel = None;
        app.pick_in_cell(cell, (0, 5), 10, 2);
        assert_eq!(sel(&app), None, "a fourth click counts as a first");
        // Two clicks on an empty spot (below the text) open the menu; on a space between words they do not.
        app.clicks = None;
        app.pick_in_cell(cell, (1, 4), 10, 3);
        app.pick_in_cell(cell, (1, 4), 10, 3);
        assert!(matches!(app.modal, Some(Modal::Menu { .. })));
        app.modal = None;
        app.clicks = None;
        app.pick_in_cell(cell, (0, 2), 10, 2);
        app.pick_in_cell(cell, (0, 2), 10, 2);
        assert!(app.modal.is_none(), "the space after ls is a character");
        // A program that reads the mouse (Claude Code, Codex): the word is still picked, but an
        // empty spot opens no menu.
        app.panes.get_mut(&cell).unwrap().view.mouse = true;
        app.clicks = None;
        app.sel = None;
        app.picked = false;
        app.pick_in_cell(cell, (0, 5), 10, 2);
        app.pick_in_cell(cell, (0, 5), 10, 2);
        assert_eq!((sel(&app), app.picked), (Some(((0, 3), (0, 23))), true));
        app.clicks = None;
        app.sel = None;
        app.pick_in_cell(cell, (1, 4), 10, 3);
        app.pick_in_cell(cell, (1, 4), 10, 3);
        assert!(
            app.modal.is_none(),
            "no menu over a program that reads the mouse"
        );
    }
    #[test]
    fn a_click_is_an_sgr_press_and_release_at_one_based_cells() {
        assert_eq!(click_input(0, 0), "\x1b[<0;1;1M\x1b[<0;1;1m");
        assert_eq!(click_input(42, 10), "\x1b[<0;43;11M\x1b[<0;43;11m");
    }
    #[test]
    fn a_removed_project_is_not_saved_again_by_a_running_app() {
        let mut app = app_with(&[]);
        app.machines[0].projects = vec![("p".into(), "/".into())];
        let cells: Vec<u32> = app.tabs[&Id::new("", "p")]
            .list
            .iter()
            .flat_map(|t| t.tree.leaves().into_iter().copied())
            .collect();
        assert!(!app.tabs_json().is_empty());
        app.apply(Update::from_list("", Err(anyhow::anyhow!("down"))));
        assert!(
            !app.tabs_json().is_empty(),
            "failed observations preserve the view"
        );
        app.apply(Update::from_list(
            "",
            Ok(json!({"projects":[], "sessions":[], "connected":true})),
        ));
        assert!(app.tabs_json().is_empty());
        assert!(
            cells.iter().all(|c| !app.panes.contains_key(c)),
            "removed project cells are released"
        );
        assert!(app.view_json()["project"].is_null());
    }
    #[test]
    fn a_failed_list_keeps_the_documents_and_the_projects_shown() {
        let mut app = app_with(&["a"]);
        app.docs = vec![doc_row("d1", "a", true)];
        app.machines[0].projects = vec![("p".into(), "/".into())];
        app.apply(Update::from_list("", Err(anyhow::anyhow!("down"))));
        assert_eq!(app.docs.len(), 1);
        assert_eq!(app.machines[0].projects.len(), 1);
        assert_eq!(
            app.project,
            Some(Id::new("", "p")),
            "the project on screen stays"
        );
    }
    #[test]
    fn the_agent_typed_to_is_the_one_in_the_focused_cell() {
        let mut app = app_with(&["a"]);
        app.agents.push(agent_on("rm", "r", "idle"));
        app.open_agent(&a_id("a"));
        app.split(Dir::Right);
        app.show_here(&Id::new("rm", "r"));
        assert_eq!(app.current().map(|a| a.id()), Some(Id::new("rm", "r")));
        app.focus_index(0);
        assert_eq!(app.current().map(|a| a.id()), Some(a_id("a")));
        // A cell with no agent has nobody to type to.
        app.split(Dir::Down);
        assert!(app.current().is_none());
    }
    #[test]
    fn the_sidebar_window_keeps_its_more_lines_and_stays_in_range() {
        // Fits: everything shows, nothing is hidden, whatever the offset says.
        assert_eq!(side_window(5, 8, 3), (0, 5, 0, 0));
        // 20 rows in 10 lines: a "more" line below at the top, both in the middle, above at the end.
        assert_eq!(side_window(20, 10, 0), (0, 9, 0, 11));
        assert_eq!(side_window(20, 10, 4), (4, 8, 4, 8));
        assert_eq!(side_window(20, 10, 99), (11, 9, 11, 0));
        // Too little room for the lines: rows are cut, not hidden behind markers.
        assert_eq!(side_window(20, 2, 5), (0, 2, 0, 18));
    }

    fn sidebar_boundary_app() -> App {
        let mut app = app_with(&[]);
        app.machines[0].label = "host-a".into();
        app.machines[0].connected = true;
        app.machines[0].load = json!({"free":"2/4 free"});
        app.machines[0].projects = ["my-project", "tools", "long-project-name-extra"]
            .map(|name| (name.into(), format!("/{name}")))
            .to_vec();
        for (name, project, status) in [
            ("proj-main", "my-project", "idle"),
            ("proj-worker", "my-project", "working"),
            ("tools-check", "tools", "blocked"),
        ] {
            let mut a = agent(name, status);
            a.project = project.into();
            app.agents.push(a);
        }
        let mut away = Mach::for_test("host-b", "host-b");
        away.projects = vec![("cached-project".into(), "/cached-project".into())];
        away.set_away_at(1_700_000_000);
        app.machines
            .extend([away, Mach::for_test("host-c", "host-c")]);
        let mut remote = agent_on("host-b", "remote-main", "idle");
        remote.project = "cached-project".into();
        app.agents.push(remote);
        app.collapsed.insert(Id::new("", "long-project-name-extra"));
        app.set_project(Some(Id::new("", "my-project")));
        app
    }

    #[test]
    #[ignore = "native sidebar cell captures; set PCTL_SIDEBAR_FIXTURE to a JSON path"]
    fn sidebar_boundary_native_fixture() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut captures = vec![];
        for dark in [false, true] {
            for mode in ["multi", "collapsed", "single", "scrolled"] {
                for width in [12, 26, 40] {
                    let mut app = sidebar_boundary_app();
                    app.pal = ThemeName::Portal.device_palette(dark);
                    app.sidebar_w = width;
                    if mode == "collapsed" {
                        app.collapsed_machines
                            .extend(["host-b".into(), "host-c".into()]);
                    } else if mode == "single" {
                        app.machines.truncate(1);
                        app.agents.retain(|a| a.machine.is_empty());
                    }
                    let height = if mode == "scrolled" { 8 } else { 25 };
                    if mode == "scrolled" {
                        app.in_sidebar = true;
                        app.side_sel = app.side_rows().len() - 1;
                    }
                    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                    terminal.draw(|f| app.render_sidebar(f, f.area())).unwrap();
                    let buffer = terminal.backend().buffer();
                    let cells: Vec<_> = buffer
                        .content
                        .iter()
                        .map(|cell| {
                            json!({
                                "text":cell.symbol(), "fg":format!("{:?}", cell.fg),
                                "bg":format!("{:?}", cell.bg),
                                "bold":cell.modifier.contains(Modifier::BOLD)
                            })
                        })
                        .collect();
                    captures.push(json!({"dark":dark,"mode":mode,"width":width,
                        "height":height,"rows":app.side_rows().len(),"cells":cells}));
                }
            }
        }
        let path = std::env::var_os("PCTL_SIDEBAR_FIXTURE").expect("fixture output path");
        std::fs::write(path, serde_json::to_vec_pretty(&captures).unwrap()).unwrap();
    }

    #[test]
    fn sidebar_boundaries_are_continuous_text_free_and_not_clickable() {
        use ratatui::{Terminal, backend::TestBackend};
        let root = tempfile::tempdir().unwrap();
        let core = Core::new(root.path().join("s"), "/not/tmux".into()).unwrap();
        for dark in [false, true] {
            for width in [12, 26, 40] {
                let mut app = sidebar_boundary_app();
                app.pal = ThemeName::Portal.device_palette(dark);
                app.sidebar_w = width;
                let mut terminal = Terminal::new(TestBackend::new(width, 30)).unwrap();
                terminal.draw(|f| app.render_sidebar(f, f.area())).unwrap();
                let buffer = terminal.backend().buffer();
                let mut faint = 0;
                let mut strong = 0;
                for y in 1..30 {
                    let text: String = (0..width).map(|x| buffer[(x, y)].symbol()).collect();
                    if text.contains('─') || text.contains('━') {
                        let glyph = if text.contains('━') { '━' } else { '─' };
                        assert!(
                            text.chars().all(|c| c == glyph),
                            "boundary contains text: {text:?}"
                        );
                        if glyph == '━' {
                            strong += 1;
                        } else {
                            faint += 1;
                        }
                        assert!(
                            !app.hits.iter().any(|(r, _)| r.contains((0, y).into())),
                            "separator is actionable"
                        );
                        let project = app.project.clone();
                        let collapsed = app.collapsed_machines.clone();
                        app.mouse(
                            &core,
                            MouseEvent {
                                kind: MouseEventKind::Down(MouseButton::Left),
                                column: 0,
                                row: y,
                                modifiers: KeyModifiers::NONE,
                            },
                        );
                        assert_eq!(app.project, project);
                        assert_eq!(app.collapsed_machines, collapsed);
                    }
                }
                assert_eq!(
                    (faint, strong),
                    (2, 3),
                    "one row between projects and before each device"
                );
                app.in_sidebar = true;
                app.side_sel = app
                    .side_rows()
                    .iter()
                    .position(|r| *r == SideRow::Agent(a_id("proj-worker")))
                    .unwrap();
                app.sidebar_key(&core, key_of(KeyCode::Down));
                assert_eq!(
                    app.side_rows()[app.side_sel],
                    SideRow::Project(Id::new("", "tools"))
                );
                app.sidebar_key(&core, key_of(KeyCode::Up));
                assert_eq!(
                    app.side_rows()[app.side_sel],
                    SideRow::Agent(a_id("proj-worker"))
                );
            }
        }
    }

    #[test]
    fn sidebar_boundary_navigation_matches_the_visible_hit_rows_after_resize_and_scroll() {
        use ratatui::{Terminal, backend::TestBackend};
        let root = tempfile::tempdir().unwrap();
        let core = Core::new(root.path().join("s"), "/not/tmux".into()).unwrap();
        let targets: Vec<_> = sidebar_boundary_app()
            .side_rows()
            .into_iter()
            .filter_map(|row| match &row {
                SideRow::Project(id) => Some((row.clone(), Hit::Project(id.clone()))),
                SideRow::Machine(id) => Some((row.clone(), Hit::Machine(id.clone()))),
                _ => None,
            })
            .collect();
        let mut checked = 0;
        for dark in [false, true] {
            for width in [12, 26, 40] {
                for height in [6, 25] {
                    for edge in [0, width - 1] {
                        for (row, target) in &targets {
                            let mut app = sidebar_boundary_app();
                            app.pal = ThemeName::Portal.device_palette(dark);
                            app.sidebar_w = width;
                            app.in_sidebar = true;
                            let i = app.side_rows().iter().position(|r| r == row).unwrap();
                            app.side_sel = i;
                            let keys = if i
                                == app
                                    .side_rows()
                                    .iter()
                                    .position(SideRow::selectable)
                                    .unwrap()
                            {
                                [KeyCode::Down, KeyCode::Up]
                            } else {
                                [KeyCode::Up, KeyCode::Down]
                            };
                            for key in keys {
                                app.sidebar_key(&core, key_of(key));
                            }
                            assert_eq!(app.side_rows().get(app.side_sel), Some(row));
                            let mut terminal =
                                Terminal::new(TestBackend::new(width, height)).unwrap();
                            terminal.draw(|f| app.render_sidebar(f, f.area())).unwrap();
                            let rect = app
                                .hits
                                .iter()
                                .find(|(_, hit)| hit == target)
                                .map(|(rect, _)| *rect)
                                .expect("focused row is revealed and clickable");
                            assert!(rect.y > 0 && rect.y < height);
                            assert_eq!(rect.width, width, "the label keeps its full hit row");
                            app.mouse(
                                &core,
                                MouseEvent {
                                    kind: MouseEventKind::Down(MouseButton::Left),
                                    column: edge,
                                    row: rect.y,
                                    modifiers: KeyModifiers::NONE,
                                },
                            );
                            match target {
                                Hit::Project(id) => assert_eq!(app.project.as_ref(), Some(id)),
                                Hit::Machine(id) => assert!(app.collapsed_machines.contains(id)),
                                _ => unreachable!(),
                            }
                            checked += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(checked, 168);
    }

    #[test]
    fn a_row_is_revealed_with_the_least_scroll() {
        let (len, cap) = (30, 10);
        for i in 0..len {
            for off in [0, 3, 12, 21, 99] {
                let o = reveal(len, cap, off, i);
                let (first, shown, ..) = side_window(len, cap, o);
                assert!(first <= i && i < first + shown, "row {i} from {off}: {o}");
                if i >= side_window(len, cap, off).0
                    && i < side_window(len, cap, off).0 + side_window(len, cap, off).1
                {
                    assert_eq!(o, side_window(len, cap, off).0, "already shown: no scroll");
                }
            }
        }
    }

    #[test]
    fn a_taller_pane_can_be_scrolled_back_over_its_own_hidden_top() {
        let view = View {
            history: 100,
            size: (80, 40),
            ..View::default()
        };
        assert_eq!(
            view.max_scroll(24),
            116,
            "history plus the 16 rows above the cell"
        );
        assert_eq!(view.max_scroll(40), 100, "a pane as tall as its cell");
        assert_eq!(view.max_scroll(60), 100, "a cell taller than the pane");
        let flat = View {
            size: (80, 40),
            ..View::default()
        };
        assert_eq!(
            flat.max_scroll(24),
            16,
            "no history: the rows the cell hides"
        );
    }
    #[test]
    fn a_list_answer_becomes_an_update() {
        let ok = json!({"ok": true, "sessions": [{"name": "a"}], "projects": [{"name": "p", "root": "/r"}], "connected": true});
        let u = Update::from_list("rm", Ok(ok));
        assert_eq!(u.machine, "rm");
        assert_eq!(u.agents.expect("agents").len(), 1);
        assert_eq!(u.projects, [("p".to_string(), "/r".to_string())]);
        assert!(u.connected);
        // Sessions that could not be read still list the projects and the server.
        let part = json!({"sessions": [], "error": "no registry", "projects": [{"name": "p", "root": "/r"}], "connected": true});
        let u = Update::from_list("", Ok(part));
        assert_eq!(u.agents.expect_err("error"), "no registry");
        assert_eq!(u.projects.len(), 1);
        // A bridge that answered "not ok", and one that did not answer at all.
        let bad = Update::from_list("rm", Ok(json!({"ok": false, "error": "boom"})));
        assert_eq!(bad.agents.expect_err("error"), "boom");
        let gone = Update::from_list("rm", Err(anyhow::anyhow!("down: eof")));
        assert!(gone.agents.is_err() && !gone.connected);
    }
    #[test]
    fn closing_the_last_session_gives_the_app_a_short_single_line_notice() {
        use ratatui::backend::TestBackend;
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "/does-not-exist".into()).unwrap();
        let p = core.register_project("p", d.path()).unwrap();
        core.register_agent(&p.id, "w", d.path(), vec!["/bin/cat".into()], "generic")
            .unwrap();
        let reply = bridge::act(&core, &json!({"action":"close","agent":"w"})).unwrap();
        let notice = said(&reply, "Ended w".into());
        assert_eq!(notice, "Project p is now empty");
        let mut app = app_with(&[]);
        app.say(notice);
        let mut terminal = Terminal::new(TestBackend::new(140, 1)).unwrap();
        terminal.draw(|f| app.render_status(f, f.area())).unwrap();
        let b = terminal.backend().buffer();
        let text: String = (0..140).map(|x| b[(x, 0)].symbol()).collect();
        assert!(text.contains("Project p is now empty"), "{text}");
        assert!(!text.contains("remove it with"), "{text}");
    }
    #[test]
    fn gone_empty_project_has_a_remove_row_without_unregistering_it() {
        use ratatui::backend::TestBackend;
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "tmux".into()).unwrap();
        let root = d.path().join("root");
        std::fs::create_dir(&root).unwrap();
        core.register_project("a-long-project-name-that-keeps-going", &root)
            .unwrap();
        let moved = d.path().join("moved");
        std::fs::rename(&root, &moved).unwrap();
        let mut app = app_with(&[]);
        app.apply(Update::from_list(
            "",
            Ok(json!({
                "projects":[{"name":"a-long-project-name-that-keeps-going","root":"/missing","gone":true}],
                "sessions":[], "connected":true
            })),
        ));
        let mut terminal = Terminal::new(TestBackend::new(40, 15)).unwrap();
        terminal.draw(|f| app.render_sidebar(f, f.area())).unwrap();
        let b = terminal.backend().buffer();
        let text: Vec<String> = (0..15)
            .map(|y| (0..40).map(|x| b[(x, y)].symbol()).collect())
            .collect();
        assert!(text.join("\n").contains("(gone)"), "{text:?}");
        let (y, x) = text
            .iter()
            .enumerate()
            .find_map(|(y, l)| l.find("Remove").map(|x| (y, x)))
            .expect("Remove is visible");
        app.mouse(
            &core,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: x as u16,
                row: y as u16,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(
            matches!(app.modal, Some(Modal::Confirm { act:Act::RemoveProject(_,Some(ref seen)), .. }) if seen.is_empty())
        );
        assert_eq!(
            app.machines[0].projects.len(),
            1,
            "only explicit removal unregisters it"
        );
        assert_eq!(core.registry().unwrap().projects.len(), 1);
        app.modal_key(&core, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(core.registry().unwrap().projects.is_empty());
        assert!(moved.is_dir(), "Remove keeps the moved folder");
    }
    fn duplicate_native_move_refuses(ordered: bool) {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path().join("s"), "/missing-tmux".into()).unwrap();
        let first_root = dir.path().join("first");
        let last_root = dir.path().join("last");
        std::fs::create_dir(&first_root).unwrap();
        std::fs::create_dir(&last_root).unwrap();
        let first = core.register_project("p", &first_root).unwrap();
        core.register_project("other", dir.path()).unwrap();
        core.register_project("p", &last_root).unwrap();
        if ordered {
            core.order_project(Some(&first.id), true, &[]).unwrap();
        }
        let before = std::fs::read(core.state.join("registry.json")).unwrap();
        let mut app = app_with(&[]);
        app.apply(Update::from_list("", bridge::list(&core)));
        app.project_details(p(), "Folder available".into());
        let before_view = app.view_json();
        let Some(Modal::Menu { items, .. }) = &app.modal else {
            panic!("project details missing")
        };
        assert_eq!(
            items[0].0,
            format!("Root: {}", first.root),
            "details display the first root"
        );
        let index = items
            .iter()
            .position(|(name, _)| name == "Move up")
            .unwrap();
        app.menu_pick(&core, index);
        assert_eq!(
            std::fs::read(core.state.join("registry.json")).unwrap(),
            before,
            "ambiguous native name must never move the last matching ID or claim authority"
        );
        assert!(
            app.notice.contains("ambiguous project name"),
            "{}",
            app.notice
        );
        assert_eq!(app.view_json(), before_view);
    }
    #[test]
    fn duplicate_native_move_refuses_before_owner_authority() {
        duplicate_native_move_refuses(false);
    }
    #[test]
    fn duplicate_native_move_refuses_after_owner_authority() {
        duplicate_native_move_refuses(true);
    }

    #[test]
    fn open_project_move_menu_cannot_retarget_a_recreated_name() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path().join("s"), "/missing-tmux".into()).unwrap();
        let old = core.register_project("p", dir.path()).unwrap();
        core.register_project("other", dir.path()).unwrap();
        core.order_project(Some(&old.id), true, &[]).unwrap();
        let mut app = app_with(&[]);
        app.apply(Update::from_list("", bridge::list(&core)));
        app.project_details(p(), "Folder available".into());
        let Some(Modal::Menu { items, .. }) = &app.modal else {
            panic!("project details missing")
        };
        let index = items
            .iter()
            .position(|(name, _)| name == "Move up")
            .unwrap();
        core.remove_project(&old.id).unwrap();
        let replacement = core.register_project("p", &core.state).unwrap();
        assert_ne!(old.id, replacement.id);
        app.apply(Update::from_list("", bridge::list(&core)));
        let before = std::fs::read(core.state.join("registry.json")).unwrap();
        let view = app.view_json();
        app.menu_pick(&core, index);
        assert_eq!(
            std::fs::read(core.state.join("registry.json")).unwrap(),
            before,
            "the old menu must send its captured ID, never resolve the replacement by name"
        );
        assert!(
            app.notice.contains("project ID not found"),
            "{}",
            app.notice
        );
        assert_eq!(app.view_json(), view);
    }

    #[test]
    fn authoritative_project_refresh_preserves_view_and_ignores_legacy_rank() {
        let mut app = app_with(&["a"]);
        app.projects
            .load(&json!({"hidden":[["", "other"]],"order":[["", "p"],["", "other"]]}));
        let reply = |ordered| {
            json!({"connected":true,"sessions":[],"project_ordered":ordered,
            "projects":[{"name":"other","id":"other-id","root":"/other"}, {"name":"p","id":"p-id","root":"/p"}]})
        };
        app.apply(Update::from_list("", Ok(reply(false))));
        assert_eq!(app.ordered_projects(&app.machines[0])[0].0, "p");
        let view = app.view_json();
        let tabs = app.tabs_json();
        let project = app.project.clone();
        app.apply(Update::from_list("", Ok(reply(true))));
        assert_eq!(app.ordered_projects(&app.machines[0])[0].0, "other");
        assert_eq!(app.view_json(), view);
        assert_eq!(app.tabs_json(), tabs);
        assert_eq!(app.project, project);
        assert!(app.projects.hidden(&Id::new("", "other")));
        assert_eq!(app.machines[0].project_ids["p"], "p-id");
    }

    #[test]
    fn project_manager_scrolls_and_hide_retains_layout_and_stop_snapshot() {
        use ratatui::backend::TestBackend;
        let mut app = app_with(&["a", "b"]);
        app.machines[0].projects = vec![("p".into(), "/p".into())];
        app.open_agent(&a_id("a"));
        let layout = app.tabs_json();
        let cells = app.panes.len();
        app.hide_project(&p());
        assert!(
            app.project.is_none()
                && app
                    .side_rows()
                    .iter()
                    .all(|r| matches!(r, SideRow::Memory(_)))
        );
        assert_eq!(app.tabs_json(), layout);
        assert_eq!(app.panes.len(), cells);
        assert!(app.ending.is_empty());
        app.toggle_project(&p());
        assert!(
            app.side_rows()
                .iter()
                .any(|r| matches!(r, SideRow::Project(_)))
        );
        app.confirm_project_stop(p());
        let Some(Modal::Confirm {
            act: Act::StopProjectRuns(_, runs),
            ..
        }) = &app.modal
        else {
            panic!("confirmation missing");
        };
        assert_eq!(runs, &[("a".into(), "r".into()), ("b".into(), "r".into())]);
        app.machines[0].projects = (0..100)
            .map(|i| (format!("project{i}"), "/p".into()))
            .collect();
        app.project_manager();
        if let Some(Modal::Menu { sel, .. }) = &mut app.modal {
            *sel = 100;
        }
        let mut term = Terminal::new(TestBackend::new(50, 12)).unwrap();
        term.draw(|f| app.render_modal(f, f.area())).unwrap();
        assert!(app.hits.iter().any(|(_, h)| *h == Hit::Menu(0, 100)));
        assert!(app.hits.iter().all(|(r, _)| r.bottom() <= 12));
        app.hits.clear();
        app.modal = Some(Modal::Confirm {
            text: "long target list ".repeat(100),
            scroll: u16::MAX,
            button: "Stop sessions",
            act: Act::Projects,
        });
        term.draw(|f| app.render_modal(f, f.area())).unwrap();
        assert!(
            app.hits
                .iter()
                .any(|(r, h)| *h == Hit::Submit && r.bottom() <= 12)
        );
    }
    #[test]
    fn view_save_preserves_unreadable_preferences_and_commits_noop_intent_once() {
        let d = tempfile::tempdir().unwrap();
        let place = d.path().join("app-view.json");
        let mut app = app_with(&[]);
        app.save_view(&place, true);
        let beta = Id::new("", "beta");
        app.toggle_project(&beta);
        app.toggle_project(&beta);
        let mut concurrent: Value =
            serde_json::from_slice(&std::fs::read(&place).unwrap()).unwrap();
        concurrent["project_preferences"]["hidden"] = json!([["", "beta"]]);
        crate::atomic_json(&place, &concurrent).unwrap();
        app.save_view(&place, true);
        let shown: Value = serde_json::from_slice(&std::fs::read(&place).unwrap()).unwrap();
        assert_eq!(
            shown["project_preferences"]["hidden"],
            json!([]),
            "explicit show commits even when this viewer returned to its launch baseline"
        );
        let mut other: Value = serde_json::from_slice(&std::fs::read(&place).unwrap()).unwrap();
        other["project_preferences"]["hidden"] = json!([["", "beta"]]);
        crate::atomic_json(&place, &other).unwrap();
        app.set_project(None);
        app.save_view(&place, true);
        let saved: Value = serde_json::from_slice(&std::fs::read(&place).unwrap()).unwrap();
        assert_eq!(
            saved["project_preferences"]["hidden"],
            json!([["", "beta"]])
        );
        app.toggle_project(&beta);
        std::fs::write(&place, b"invalid JSON, retain this evidence").unwrap();
        app.save_view(&place, true);
        assert_eq!(
            std::fs::read(&place).unwrap(),
            b"invalid JSON, retain this evidence"
        );
        assert!(app.notice.starts_with("View settings not saved:"));
        crate::atomic_json(&place, &saved).unwrap();
        app.save_view(&place, true);
        let repaired: Value = serde_json::from_slice(&std::fs::read(&place).unwrap()).unwrap();
        assert_eq!(
            repaired["project_preferences"]["hidden"],
            json!([["", "beta"]])
        );
    }
    #[test]
    fn delayed_project_replies_cannot_replace_another_host_or_new_form() {
        let mut app = app_with(&[]);
        let old = Id::new("ra", "same");
        let current = Id::new("rb", "same");
        app.project_check = Some("new-request".into());
        let title = format!("Checking same on {}…", app.label("rb"));
        app.modal = Some(Modal::Menu {
            title: title.clone(),
            items: vec![],
            x: 0,
            y: 0,
            sel: 0,
        });
        app.finish(
            Task::ProjectInfo(old, "old-request".into(), None),
            Ok(json!({"ok":true,"path_status":"wrong host"})),
        );
        assert!(matches!(&app.modal, Some(Modal::Menu {title:t,..}) if t == &title));
        app.root_form(current.clone());
        let Some(Modal::Form(f)) = &app.modal else {
            panic!();
        };
        let old_request = f.request.clone();
        app.root_form(current.clone());
        if let Some(Modal::Form(f)) = &mut app.modal {
            f.fields[0].value = "new unsaved root".into();
            f.busy = true;
        }
        app.finish(
            Task::ProjectRoot(current.clone(), old_request),
            Ok(json!({"ok":true})),
        );
        assert!(
            matches!(&app.modal, Some(Modal::Form(f)) if f.fields[0].value == "new unsaved root" && f.busy)
        );
        app.project_stop_result(current, "partial result".into());
        assert!(
            matches!(&app.modal, Some(Modal::Form(f)) if f.fields[0].value == "new unsaved root")
        );
        assert!(app.project_result.is_some());
    }
    #[test]
    fn a_late_open_for_a_hidden_project_cannot_blank_the_current_view() {
        let mut app = app_with(&["a"]);
        app.machines[0].projects = vec![("p".into(), "/p".into()), ("q".into(), "/q".into())];
        app.open_agent(&a_id("a"));
        let cell = app.focused();
        let q = Id::new("", "q");
        app.set_project(Some(q.clone()));
        app.hide_project(&p());
        let focus = app.focused();
        app.goto_cell(cell);
        assert_eq!(app.project, Some(q));
        assert_eq!(app.focused(), focus);
        assert!(app.projects.hidden(&p()));
    }
    #[test]
    fn a_contended_view_save_keeps_intent_for_the_next_flush() {
        use fs2::FileExt;
        let d = tempfile::tempdir().unwrap();
        let place = d.path().join("app-view.json");
        let mut app = app_with(&[]);
        app.save_view(&place, true);
        let guard = std::fs::File::open(d.path().join("registry.lock")).unwrap();
        guard.lock_exclusive().unwrap();
        app.toggle_project(&Id::new("", "beta"));
        app.view_checked = Instant::now() - Duration::from_secs(2);
        app.save_view(&place, false);
        let old: Value = serde_json::from_slice(&std::fs::read(&place).unwrap()).unwrap();
        assert_eq!(old["project_preferences"]["hidden"], json!([]));
        drop(guard);
        app.save_view(&place, true);
        let saved: Value = serde_json::from_slice(&std::fs::read(&place).unwrap()).unwrap();
        assert_eq!(
            saved["project_preferences"]["hidden"],
            json!([["", "beta"]])
        );
    }
    #[test]
    fn a_rename_box_edits_at_a_cursor_by_key_click_and_paste() {
        let (_d, core, mut app) = cascade_fixture();
        let key = |app: &mut App, code: KeyCode, m: KeyModifiers| {
            app.modal_key(&core, KeyEvent::new(code, m))
        };
        let value = |app: &App| match &app.modal {
            Some(Modal::Form(f)) => (f.fields[0].value.clone(), f.fields[0].at),
            _ => panic!("no form"),
        };
        app.name_form(Act::RenameProject(Id::new("", "alpha"), None));
        for code in [KeyCode::Left, KeyCode::Left] {
            key(&mut app, code, KeyModifiers::NONE);
        }
        key(&mut app, KeyCode::Char('X'), KeyModifiers::NONE);
        assert_eq!(
            value(&app).0,
            "alpXha",
            "Left moves into the middle; a letter goes in there"
        );
        key(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        key(&mut app, KeyCode::Delete, KeyModifiers::NONE);
        assert_eq!(
            value(&app),
            ("alpa".into(), 3),
            "Backspace and Delete at the cursor"
        );
        key(&mut app, KeyCode::Home, KeyModifiers::NONE);
        key(&mut app, KeyCode::Char('_'), KeyModifiers::NONE);
        key(&mut app, KeyCode::End, KeyModifiers::NONE);
        key(&mut app, KeyCode::Char('2'), KeyModifiers::NONE);
        assert_eq!(value(&app).0, "_alpa2", "Home and End");
        key(&mut app, KeyCode::Char('a'), KeyModifiers::CONTROL);
        assert_eq!(
            value(&app),
            ("_alpa2".into(), 0),
            "ctrl+a is the start, not a letter"
        );
        key(&mut app, KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(value(&app).1, 6, "ctrl+e is the end");
        // A click on the drawn text puts the cursor under it; a paste goes in there.
        cascade_frame(&mut app, 160, 45);
        let (row, x) = app
            .hits
            .iter()
            .find_map(|(r, h)| match h {
                Hit::Field(0, x, 0) => Some((*r, *x)),
                _ => None,
            })
            .expect("the field's row");
        app.mouse(
            &core,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: x + 3,
                row: row.y,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert_eq!(value(&app).1, 3, "a click three columns into the text");
        app.handle(&core, Event::Paste("-b-".into()));
        assert_eq!(value(&app), ("_al-b-pa2".into(), 6));
        let frame = cascade_frame(&mut app, 160, 45).join("\n");
        assert!(frame.contains("_al-b-pa2"), "{frame}");
        // The tab name: a move keeps the offered name, the next letter goes in at the cursor.
        app.modal = Some(Modal::Rename {
            tab: "t".into(),
            text: "main".into(),
            at: line::END,
            fresh: true,
            seen: 0,
        });
        key(&mut app, KeyCode::Left, KeyModifiers::NONE);
        key(&mut app, KeyCode::Char('X'), KeyModifiers::NONE);
        assert!(matches!(&app.modal, Some(Modal::Rename { text, .. }) if text == "maiXn"));
        app.modal = Some(Modal::Rename {
            tab: "t".into(),
            text: "main".into(),
            at: line::END,
            fresh: true,
            seen: 0,
        });
        key(&mut app, KeyCode::Char('w'), KeyModifiers::NONE);
        assert!(
            matches!(&app.modal, Some(Modal::Rename { text, .. }) if text == "w"),
            "the first letter still replaces the offered name"
        );
    }
    #[test]
    fn rename_tab_scrolled_past_a_wide_letter_draws_and_clicks_on_the_drawn_text() {
        use ratatui::backend::TestBackend;
        let (_d, core, mut app) = cascade_fixture();
        app.modal = Some(Modal::Rename {
            tab: "t".into(),
            text: String::new(),
            at: line::END,
            fresh: false,
            seen: 0,
        });
        app.handle(&core, Event::Paste("한".repeat(30)));
        let mut term = Terminal::new(TestBackend::new(160, 45)).unwrap();
        app.hits.clear();
        term.draw(|f| app.render_modal(f, f.area())).unwrap();
        let (x, skip) = app
            .hits
            .iter()
            .find_map(|(_, h)| match h {
                Hit::RenameText(x, skip) => Some((*x, *skip)),
                _ => None,
            })
            .expect("the tab name's row");
        // The text drawn starts on a letter, and the cursor sits right after the last one drawn.
        assert_eq!(
            skip % 2,
            0,
            "the drawing starts on a letter boundary: {skip}"
        );
        let cursor = term.get_cursor_position().unwrap();
        let row: String = {
            let b = term.backend().buffer();
            (x..160)
                .map(|c| b[(c, cursor.y)].symbol().to_string())
                .collect()
        };
        let drawn = row.chars().filter(|c| *c == '한').count() as u16;
        assert_eq!(cursor.x, x + 2 * drawn, "{row}");
        // A click on the right half of the first drawn letter puts the cursor after it.
        let (first, y) = (skip / 2, cursor.y);
        app.mouse(
            &core,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: x + 1,
                row: y,
                modifiers: KeyModifiers::NONE,
            },
        );
        app.modal_key(&core, KeyEvent::new(KeyCode::Char('Z'), KeyModifiers::NONE));
        let Some(Modal::Rename { text, .. }) = &app.modal else {
            panic!("no box")
        };
        assert_eq!(
            text.chars().position(|c| c == 'Z'),
            Some(first + 1),
            "{text}"
        );
    }
    fn cascade_fixture() -> (tempfile::TempDir, Core, App) {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "tmux".into()).unwrap();
        core.register_project("p", d.path()).unwrap();
        core.register_project("q", d.path()).unwrap();
        let mut app = app_with(&[]);
        app.machines[0].label = "host-a".into();
        app.machines[0].projects = vec![
            ("p".into(), d.path().display().to_string()),
            ("q".into(), d.path().display().to_string()),
        ];
        app.project_manager();
        (d, core, app)
    }
    fn cascade_frame(app: &mut App, width: u16, height: u16) -> Vec<String> {
        use ratatui::backend::TestBackend;
        app.hits.clear();
        let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
        term.draw(|f| app.render_modal(f, f.area())).unwrap();
        let b = term.backend().buffer();
        (0..height)
            .map(|y| (0..width).map(|x| b[(x, y)].symbol()).collect())
            .collect()
    }
    #[test]
    fn cascade_hide_from_the_context_menu_removes_only_the_sidebar_row() {
        let (_d, core, mut app) = cascade_fixture();
        let hidden = Id::new("", "q");
        app.project_menu(hidden.clone(), 5, 5);
        cascade_frame(&mut app, 160, 25);
        let (row, _) = app
            .hits
            .iter()
            .find(|(_, h)| *h == Hit::Menu(0, 1))
            .unwrap();
        app.mouse(
            &core,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: row.x,
                row: row.y,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(app.projects.hidden(&hidden));
        assert!(!app.side_rows().contains(&SideRow::Project(hidden.clone())));
        assert!(matches!(&app.modal,Some(Modal::Menu {title,..}) if title=="q"));
        app.modal_key(&core, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.modal.is_none());
        assert!(!app.side_rows().contains(&SideRow::Project(hidden)));
    }
    #[test]
    fn manage_projects_mark_toggles_in_place_and_the_name_opens_details() {
        let (_d, core, mut app) = cascade_fixture();
        let q = Id::new("", "q");
        let click = |app: &mut App, column: u16, row: u16| {
            app.mouse(
                &core,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column,
                    row,
                    modifiers: KeyModifiers::NONE,
                },
            )
        };
        let text = cascade_frame(&mut app, 160, 25).join("\n");
        assert!(
            text.contains("[●] q") && !text.contains("visible"),
            "{text}"
        );
        // Rows: Add project…, p, q.
        let mark = |app: &App| {
            app.hits
                .iter()
                .find(|(_, h)| *h == Hit::MenuMark(0, 2))
                .map(|(r, _)| *r)
                .unwrap()
        };
        let m = mark(&app);
        assert_eq!(m.width, 5, "the mark and the blanks around it");
        // Either edge of the mark toggles; the menu stays, on the same row, and the sidebar follows.
        for (x, hidden) in [(m.x, true), (m.right() - 1, false)] {
            click(&mut app, x, m.y);
            assert_eq!(app.projects.hidden(&q), hidden);
            assert_eq!(
                app.side_rows().contains(&SideRow::Project(q.clone())),
                !hidden
            );
            assert!(app.menu_parents.is_empty());
            assert!(
                matches!(&app.modal, Some(Modal::Menu { title, sel: 2, items, .. })
                    if title == "Manage projects"
                        && items[2].0 == if hidden { "[ ] q" } else { "[●] q" })
            );
            assert_eq!(app.notice, if hidden { "q hidden" } else { "q shown" });
            cascade_frame(&mut app, 160, 25);
        }
        app.modal_key(&core, KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        assert!(app.projects.hidden(&q), "Space toggles the selected row");
        // The name, right after the mark, opens the details in one step.
        let m = mark(&app);
        click(&mut app, m.right(), m.y);
        assert!(app.projects.hidden(&q), "the name toggled");
        let Some(Modal::Menu { title, items, .. }) = &app.modal else {
            panic!("no details")
        };
        assert!(title.starts_with("q · "), "{title}");
        assert!(items.iter().any(|(t, _)| t == "○ Hidden"));
        app.menu_pick(&core, 2);
        assert!(!app.projects.hidden(&q));
        assert!(matches!(&app.modal, Some(Modal::Menu { items, .. }) if items[2].0 == "● Shown"));
        assert!(
            matches!(&app.menu_parents[..], [Modal::Menu { items, .. }] if items[2].0 == "[●] q")
        );
    }
    #[test]
    fn cascade_rechecking_details_replaces_only_the_current_menu() {
        for width in [160, 45] {
            for row in [0, 1] {
                let (_d, core, mut app) = cascade_fixture();
                app.menu_pick(&core, 1);
                for _ in 0..2 {
                    app.menu_pick(&core, row);
                    assert_eq!(
                        app.menu_parents.len(),
                        1,
                        "recheck stacked duplicate details"
                    );
                    assert!(matches!(app.modal, Some(Modal::Menu {sel,..}) if sel==row));
                    let text = cascade_frame(&mut app, width, 25).join("\n");
                    assert!(text.contains("p · host-a"));
                    if width == 160 {
                        assert!(text.contains("Manage projects"), "{text}");
                    }
                }
                app.modal_key(&core, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
                assert!(
                    cascade_frame(&mut app, width, 25)
                        .join("\n")
                        .contains("Manage projects")
                );
            }
        }
    }
    #[test]
    fn cascade_back_to_projects_has_no_forward_arrow_and_still_returns() {
        for width in [160, 45] {
            let (_d, core, mut app) = cascade_fixture();
            app.menu_pick(&core, 1);
            let text = cascade_frame(&mut app, width, 25).join("\n");
            assert!(text.contains("Back to projects"));
            assert!(
                !text.contains("Back to projects ›"),
                "Back has a forward arrow"
            );
            app.menu_pick(&core, 7);
            assert!(app.menu_parents.is_empty());
            assert!(
                cascade_frame(&mut app, width, 25)
                    .join("\n")
                    .contains("Manage projects")
            );
        }
    }
    #[test]
    fn cascade_wide_keeps_the_parent_and_narrow_left_returns_to_it() {
        for width in [160, 45] {
            let (_d, core, mut app) = cascade_fixture();
            app.menu_pick(&core, 1);
            let lines = cascade_frame(&mut app, width, 25);
            assert!(lines.join("\n").contains("p · host-a"));
            if width == 160 {
                assert!(
                    lines.join("\n").contains("Manage projects"),
                    "parent menu was replaced"
                );
                assert!(
                    lines[3].contains("p · host-a"),
                    "child does not start at the selected parent row: {lines:?}"
                );
            } else {
                assert!(
                    !lines.join("\n").contains("Manage projects"),
                    "narrow screen overlays the parent"
                );
            }
            app.modal_key(&core, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
            assert!(
                cascade_frame(&mut app, width, 25)
                    .join("\n")
                    .contains("Manage projects"),
                "Left lost the parent"
            );
            app.modal_key(&core, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            assert!(app.modal.is_none());
        }
    }
    #[test]
    fn cascade_right_opens_only_menus_and_escape_pops_one_level() {
        let (_d, core, mut app) = cascade_fixture();
        app.modal_key(&core, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        app.modal_key(&core, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert!(
            cascade_frame(&mut app, 160, 25)
                .join("\n")
                .contains("p · host-a")
        );
        let before = app.projects.hidden(&p());
        app.modal_key(&core, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(
            app.projects.hidden(&p()),
            before,
            "Right ran a state-changing action"
        );
        app.modal_key(&core, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(
            cascade_frame(&mut app, 160, 25)
                .join("\n")
                .contains("Manage projects")
        );
        app.modal_key(&core, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.modal.is_none());
    }
    #[test]
    fn cascade_parent_click_switches_child_and_outside_closes_all() {
        let (_d, core, mut app) = cascade_fixture();
        app.menu_pick(&core, 1);
        let lines = cascade_frame(&mut app, 160, 25);
        let (y, x) = lines
            .iter()
            .enumerate()
            // The name, not the mark (the mark toggles); in columns, not bytes.
            .find_map(|(y, line)| line.find("] q").map(|x| (y, line[..x].chars().count() + 2)))
            .expect("parent row stays on screen");
        app.mouse(
            &core,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: x as u16,
                row: y as u16,
                modifiers: KeyModifiers::NONE,
            },
        );
        let text = cascade_frame(&mut app, 160, 25).join("\n");
        assert!(
            text.contains("q · host-a") && !text.contains("p · host-a"),
            "{text}"
        );
        app.mouse(
            &core,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 159,
                row: 24,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert!(app.modal.is_none());
        app.project_manager();
        assert!(
            !cascade_frame(&mut app, 160, 25)
                .join("\n")
                .contains("q · host-a"),
            "old child survived outside click"
        );
    }
    #[test]
    fn cascade_marks_the_selected_parent_row_and_current_child_row() {
        use ratatui::backend::TestBackend;
        let (_d, core, mut app) = cascade_fixture();
        app.menu_pick(&core, 1);
        let mut term = Terminal::new(TestBackend::new(160, 25)).unwrap();
        term.draw(|f| app.render_modal(f, f.area())).unwrap();
        for (level, item, selected) in [(0, 1, true), (0, 2, false), (1, 2, true)] {
            let row = app
                .hits
                .iter()
                .find_map(|(r, h)| (*h == Hit::Menu(level, item)).then_some(*r))
                .unwrap();
            assert_eq!(
                term.backend().buffer()[(row.x, row.y)].bg == app.pal.accent,
                selected,
                "wrong highlight at menu {level} row {item}"
            );
        }
    }
    #[test]
    fn cascade_other_menu_paths_open_left_and_fit_above_the_bottom() {
        let (_d, core, mut app) = cascade_fixture();
        // Far enough right that the child has no room there.
        app.project_menu(p(), 130, 20);
        let i = menu_labels(&app)
            .iter()
            .position(|s| s == "Manage projects…")
            .unwrap();
        app.menu_pick(&core, i);
        cascade_frame(&mut app, 160, 25);
        let frames: Vec<_> = app
            .hits
            .iter()
            .filter_map(|(r, h)| matches!(h, Hit::MenuFrame).then_some(*r))
            .collect();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[1].right(), frames[0].x, "child did not flip left");
        assert!(frames.iter().all(|r| r.right() <= 160 && r.bottom() <= 25));
        app.menu_pick(&core, 1);
        assert_eq!(
            app.menu_parents.len(),
            2,
            "the same mechanism must keep every menu ancestor"
        );
        app.modal_key(&core, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(
            cascade_frame(&mut app, 160, 25)
                .join("\n")
                .contains("Manage projects")
        );
        app.modal_key(&core, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.click(&core, Hit::Menu(2, 0));
        assert!(
            menu_labels(&app).iter().any(|s| s == "Manage projects…"),
            "stale child hit acted on its parent"
        );
        for (w, h) in [(1, 1), (2, 2), (45, 8)] {
            cascade_frame(&mut app, w, h);
        }
    }
    #[test]
    fn cascade_outside_click_closes_all_for_each_mouse_button() {
        for button in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
            let (_d, core, mut app) = cascade_fixture();
            app.menu_pick(&core, 1);
            cascade_frame(&mut app, 160, 25);
            app.mouse(
                &core,
                MouseEvent {
                    kind: MouseEventKind::Down(button),
                    column: 159,
                    row: 24,
                    modifiers: KeyModifiers::NONE,
                },
            );
            assert!(app.modal.is_none(), "outside {button:?} left the menu open");
            app.project_manager();
            assert!(
                !cascade_frame(&mut app, 160, 25)
                    .join("\n")
                    .contains("p · host-a")
            );
        }
    }
    #[test]
    fn cascade_state_changes_and_checking_keep_the_parent() {
        let (_d, core, mut app) = cascade_fixture();
        app.menu_pick(&core, 1);
        app.menu_pick(&core, 2);
        let text = cascade_frame(&mut app, 160, 25).join("\n");
        assert!(
            text.contains("[ ] p") && text.contains("p · host-a"),
            "visibility did not redraw both menus: {text}"
        );
        app.menu_pick(&core, 4);
        let text = cascade_frame(&mut app, 160, 25).join("\n");
        assert!(text.contains("Manage projects") && text.contains("p · host-a"));
        app.project_check = Some("check-1".into());
        app.modal = Some(Modal::Menu {
            title: "Checking p on host-a…".into(),
            items: vec![("Back".into(), Act::ProjectsBack)],
            x: 1,
            y: 1,
            sel: 0,
        });
        assert!(
            cascade_frame(&mut app, 160, 25)
                .join("\n")
                .contains("Manage projects")
        );
        app.finish(
            Task::ProjectInfo(p(), "check-1".into(), Some((1, 1, 1))),
            Ok(json!({"ok":true,"path_status":"Folder exists"})),
        );
        let text = cascade_frame(&mut app, 160, 25).join("\n");
        assert!(text.contains("Manage projects") && text.contains("Folder exists"));
        assert!(matches!(app.modal, Some(Modal::Menu { sel: 1, .. })));
    }

    #[test]
    fn confirmation_keeps_every_ascii_and_korean_character_at_narrow_widths() {
        use ratatui::backend::TestBackend;
        let text = "0123456789가나다라마바사아자차카타파하".repeat(8);
        for width in [40, 72, 90] {
            let mut app = app_with(&[]);
            app.modal = Some(Modal::Confirm {
                scroll: 0,
                text: text.clone(),
                button: "OK",
                act: Act::Projects,
            });
            let mut terminal = Terminal::new(TestBackend::new(width, 32)).unwrap();
            terminal.draw(|f| app.render_modal(f, f.area())).unwrap();
            let captured: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .flat_map(|c| c.symbol().chars())
                .filter(|c| c.is_ascii_digit() || ('가'..='힣').contains(c))
                .collect();
            assert_eq!(captured, text, "confirmation lost text at width {width}");
        }
    }
}
