//! Screens over tmux control mode. One `tmux -C` client per tmux session (tmux sends a client the
//! output of the panes of its own session only) tells us when a pane wrote (`%output`), and the
//! same connection answers `capture-pane` without starting a process. The bytes of `%output` are
//! not looked at: a pane that wrote is paused (what it writes meanwhile is dropped, so nothing
//! piles up in tmux or here), and the next read continues it. Nothing here is a viewer: the client
//! is `ignore-size`, and `Core::clients`, the refresh checks and `bridge::resize` leave control
//! clients out. If a client cannot start or dies, callers read with a process per read as before
//! and this tries again later.
//!
//! The app also learns here when a session's status may have changed: the output of every tracked
//! pane (not only the ones on screen), and tmux's own notices that windows closed, sessions came
//! or went, or a pane's process ended or was replaced (a subscription on `pane_dead`, `pane_pid`
//! and the run options, which change without the pane printing anything).
use crate::{
    Core,
    backend::Backend,
    bridge::{CURSOR_FORMAT, Screen, screen_from},
};
use anyhow::{Context, Result};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, Stdio},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// A reply that does not come in this long means the connection is stuck.
const REPLY_WITHIN: Duration = Duration::from_secs(2);
/// Match the existing process-per-command input bound; observer reads keep their shorter bound.
const INPUT_REPLY_WITHIN: Duration = Duration::from_secs(3);
/// After a client fails, wait this long before starting another.
const RETRY_AFTER: Duration = Duration::from_secs(60);
/// A client whose session has had no read for this long is detached: clients stay as many as the
/// sessions with a cell on screen.
const IDLE_AFTER: Duration = Duration::from_secs(30);
const LOG_CAP: u64 = 1 << 16;

/// A short-lived command connection keeps process startup outside the final input proof.
pub(crate) struct InputConnection {
    control: Arc<Control>,
    pane: String,
}
impl InputConnection {
    pub(crate) fn new(core: &Core, pane: &str) -> Result<Self> {
        let helper = core.backend().direct().input_session()?;
        let connection = Self {
            control: Control::new_mode(core, Some(helper)),
            pane: pane.into(),
        };
        let ends = Instant::now() + REPLY_WITHIN;
        while !connection.control.covers(pane) {
            anyhow::ensure!(
                Instant::now() < ends,
                "not_sent: input control connection did not become ready"
            );
            thread::sleep(Duration::from_millis(10));
        }
        Ok(connection)
    }
    pub(crate) fn tm(&self, args: &[&str]) -> Result<String> {
        let command = crate::backend::command_line(args)
            .context("not_sent: unsupported input control arguments")?;
        // None proves no write. A transmitted command's uncertain answer must never fall back.
        self.control
            .command(&self.pane, &command)
            .context("not_sent: input control connection is no longer ready")?
    }
}
impl Drop for InputConnection {
    fn drop(&mut self) {
        self.control.close();
    }
}

/// Seconds from the environment, for tests; else `default`.
fn env_secs(name: &str, default: Duration) -> Duration {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(default, Duration::from_secs)
}
fn idle_after() -> Duration {
    env_secs("PCTL_CONTROL_IDLE_SECS", IDLE_AFTER)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the parser takes out of the stream.
#[derive(Debug, PartialEq)]
pub enum Item {
    /// A pane wrote.
    Output(String),
    /// Windows or sessions came or went, or a pane's process ended.
    Changed,
    /// The answer to one command of ours: whether it worked, and what it printed.
    Reply { ok: bool, body: String },
    /// The client is over.
    Exit,
}

/// Reads a control-mode stream line by line. A block between `%begin T N F` and the `%end`/`%error`
/// with the same `T N` is one reply, whatever its lines look like (a screen row can start with
/// `%`). Blocks with flags 0 are tmux's own (the attach), not answers to us.
#[derive(Default)]
pub struct Parser {
    block: Option<Block>,
}
struct Block {
    id: String,
    ours: bool,
    lines: Vec<String>,
}

impl Parser {
    pub fn feed(&mut self, line: &str) -> Option<Item> {
        let line = line.trim_end_matches(['\n', '\r']);
        if let Some(b) = &mut self.block {
            let end = line
                .strip_prefix("%end ")
                .map(|r| (true, r))
                .or_else(|| line.strip_prefix("%error ").map(|r| (false, r)));
            if let Some((ok, rest)) = end
                && rest.split(' ').take(2).collect::<Vec<_>>().join(" ") == b.id
            {
                let b = self.block.take()?;
                return b.ours.then(|| Item::Reply {
                    ok,
                    body: b.lines.join("\n"),
                });
            }
            b.lines.push(line.to_string());
            return None;
        }
        if let Some(rest) = line.strip_prefix("%begin ") {
            let f: Vec<&str> = rest.split(' ').collect();
            self.block = Some(Block {
                id: f.iter().take(2).copied().collect::<Vec<_>>().join(" "),
                ours: f.get(2) == Some(&"1"),
                lines: vec![],
            });
            return None;
        }
        if let Some(rest) = line
            .strip_prefix("%output ")
            .or_else(|| line.strip_prefix("%extended-output "))
        {
            let pane = rest.split(' ').next().unwrap_or_default();
            return (!pane.is_empty()).then(|| Item::Output(pane.to_string()));
        }
        if line == "%exit" || line.starts_with("%exit ") {
            return Some(Item::Exit);
        }
        let notice = line.split(' ').next().unwrap_or_default();
        let changed = matches!(
            notice,
            "%window-add"
                | "%window-close"
                | "%unlinked-window-add"
                | "%unlinked-window-close"
                | "%sessions-changed"
        ) || line.starts_with(&format!("%subscription-changed {PANE} "));
        changed.then_some(Item::Changed)
    }
}

/// A command waiting for its reply. A command that runs others (`if-shell`) is followed by a
/// `display-message` of `until`: tmux answers each command it runs, so the replies up to that one
/// are all this command's.
struct Waiting {
    tx: mpsc::Sender<(bool, String)>,
    until: Option<String>,
    ok: bool,
    body: Vec<String>,
}
/// What is told that a pane wrote.
type Dirty = Arc<dyn Fn(&str) + Send + Sync>;
/// What is told that windows, sessions or pane processes changed.
type Changed = Arc<dyn Fn() + Send + Sync>;
/// The subscription that reports a pane whose process ended, was replaced (`respawn-pane`) or
/// whose run options were changed, or (for a shell) whose foreground program changed: tmux checks it
/// once a second.
const PANE: &str = "pctl-pane";

/// One `tmux -C` process attached to one session.
struct Client {
    session: String,
    input: Mutex<(ChildStdin, VecDeque<Waiting>)>,
    child: Mutex<Option<Child>>,
    alive: AtomicBool,
    ready: AtomicBool,
    used: Mutex<Instant>,
}

impl Client {
    /// Reads and control bookkeeping may fall back; mutations use `send_until` through `command`.
    fn send(&self, command: &str) -> Option<mpsc::Receiver<(bool, String)>> {
        self.send_until(command, None)?.ok()
    }

    /// Like `send`, for a command that runs others: with `until`, the replies come together, up
    /// to the one of the `display-message` that is sent after it. None means nothing was sent;
    /// a write/flush error is uncertain even when the reply channel was not queued yet.
    fn send_until(
        &self,
        command: &str,
        until: Option<String>,
    ) -> Option<Result<mpsc::Receiver<(bool, String)>>> {
        // The connection reads a line at a time: a line break (or NUL) in a quoted argument would end
        // the command and run the rest as another, so text with one is never sent; the caller
        // takes the process path, which passes arguments as they are.
        if command.contains(['\n', '\r', '\0']) {
            return None;
        }
        let (tx, rx) = mpsc::channel();
        let mut input = lock(&self.input);
        if !self.alive.load(Ordering::Relaxed) {
            return None;
        }
        let text = match &until {
            Some(mark) => format!("{command}\ndisplay-message -p {mark}"),
            None => command.to_string(),
        };
        if let Err(error) = writeln!(input.0, "{text}").and_then(|_| input.0.flush()) {
            drop(input);
            self.kill();
            // A failed write/flush can follow a complete command; never replay a mutation.
            return Some(Err(anyhow::anyhow!(
                "outcome_unknown: control write failed ({error}); do not repeat it"
            )));
        }
        input.1.push_back(Waiting {
            tx,
            until,
            ok: true,
            body: vec![],
        });
        Some(Ok(rx))
    }

    fn kill(&self) {
        self.alive.store(false, Ordering::Relaxed);
        lock(&self.input).1.clear();
        if let Some(mut c) = lock(&self.child).take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.kill();
    }
}

/// The control connections of one tmux server, started when a pane is first asked about.
pub struct Control {
    backend: Backend,
    command_only: bool,
    command_session: Option<String>,
    closing: AtomicBool,
    clients: Mutex<HashMap<String, Arc<Client>>>,
    /// Which session each pane is in, from `list-panes`; read again for a pane not in it. A pane
    /// that was not there either is not asked about again for a second (a pane that just closed
    /// is tracked until the next list, and asked about on every pass).
    sessions: Mutex<(HashMap<String, String>, HashMap<String, Instant>)>,
    /// Panes that wrote and were paused, until the next read of them.
    paused: Mutex<HashSet<String>>,
    /// Panes somebody reads: only their output is reported.
    watched: Mutex<HashSet<String>>,
    on_dirty: Mutex<Option<Dirty>>,
    /// Panes whose status is followed, with their harness and the status the list shows: their
    /// output is reported to `on_status`, and their sessions keep a client.
    tracked: Mutex<HashMap<String, (String, String)>>,
    /// Panes not followed whose session's client is kept (see `track`).
    kept: Mutex<HashSet<String>>,
    /// The process of each pane that was asked for (a pane keeps its process, so it is asked once).
    pids: Mutex<HashMap<String, String>>,
    on_status: Mutex<Option<Dirty>>,
    on_changed: Mutex<Option<Changed>>,
    /// No new client before this.
    wait_until: Mutex<Option<Instant>>,
    marks: AtomicU64,
}

impl Control {
    /// End every control connection and wait for the tmux processes (the app is about to start
    /// again in place, which leaves its children without a parent that waits for them).
    pub fn close(&self) {
        self.closing.store(true, Ordering::Relaxed);
        let clients: Vec<Arc<Client>> = lock(&self.clients).drain().map(|(_, c)| c).collect();
        for c in clients {
            c.kill();
        }
    }
    pub fn new(core: &Core) -> Arc<Control> {
        Self::new_mode(core, None)
    }

    fn new_mode(core: &Core, command_session: Option<String>) -> Arc<Control> {
        Arc::new(Control {
            backend: core.backend().direct(),
            command_only: command_session.is_some(),
            command_session,
            closing: AtomicBool::new(false),
            clients: Mutex::new(HashMap::new()),
            sessions: Mutex::new((HashMap::new(), HashMap::new())),
            paused: Mutex::new(HashSet::new()),
            watched: Mutex::new(HashSet::new()),
            on_dirty: Mutex::new(None),
            tracked: Mutex::new(HashMap::new()),
            kept: Mutex::new(HashSet::new()),
            pids: Mutex::new(HashMap::new()),
            on_status: Mutex::new(None),
            on_changed: Mutex::new(None),
            wait_until: Mutex::new(None),
            marks: AtomicU64::new(0),
        })
    }

    /// Call `f(pane)` (from the reader thread: keep it short) when a watched pane wrote.
    pub fn on_dirty(&self, f: Dirty) {
        *lock(&self.on_dirty) = Some(f);
    }

    /// The panes whose output is reported; the others are paused when they first write.
    pub fn watch(&self, panes: &[String]) {
        *lock(&self.watched) = panes.iter().cloned().collect();
    }

    /// Call `on_status(pane)` when a tracked pane wrote, and `on_changed()` on tmux's notices
    /// (both from reader threads: keep them short).
    pub fn on_status(&self, on_status: Dirty, on_changed: Changed) {
        *lock(&self.on_status) = Some(on_status);
        *lock(&self.on_changed) = Some(on_changed);
    }

    /// Follow these panes' status (`(pane, harness, status shown)`), starting the clients of their
    /// sessions. Whether every one of them has a ready client, so its changes reach us. The
    /// sessions of `kept` keep a client they have: a pane whose run no longer matches is not
    /// followed and starts no client, but its match coming back is still reported (subscription).
    pub fn track(self: &Arc<Self>, panes: &[(String, String, String)], kept: &[String]) -> bool {
        *lock(&self.kept) = kept.iter().cloned().collect();
        *lock(&self.tracked) = panes
            .iter()
            .map(|(pane, harness, status)| (pane.clone(), (harness.clone(), status.clone())))
            .collect();
        // Every pane is asked for (not only up to the first that is not ready): that starts the
        // clients of all their sessions.
        let mut ready = true;
        for (pane, ..) in panes {
            ready &= self.client_for(pane).is_some();
        }
        ready
    }

    /// The process a pane runs, over the connection (asked once per pane). None without a ready
    /// client or an answer.
    pub fn pane_pid(self: &Arc<Self>, pane: &str) -> Option<String> {
        if let Some(pid) = lock(&self.pids).get(pane) {
            return Some(pid.clone());
        }
        let client = self.client_for(pane)?;
        let reply = client
            .send(&format!("display-message -p -t {pane} '#{{pane_pid}}'"))?
            .recv_timeout(REPLY_WITHIN)
            .ok()?;
        let pid = reply.1.trim().to_string();
        (reply.0 && !pid.is_empty()).then(|| {
            lock(&self.pids).insert(pane.to_string(), pid.clone());
            pid
        })
    }

    /// The harness of a tracked pane and the status the list shows; None once it is not tracked.
    pub fn tracked(&self, pane: &str) -> Option<(String, String)> {
        lock(&self.tracked).get(pane).cloned()
    }

    /// Whether the output of this pane reaches us, so it need not be polled. Starts the client of
    /// its session when there is none.
    pub fn covers(self: &Arc<Self>, pane: &str) -> bool {
        self.client_for(pane).is_some()
    }

    fn session_of(&self, pane: &str) -> Option<String> {
        if let Some(session) = &self.command_session {
            return Some(session.clone());
        }
        {
            let sessions = lock(&self.sessions);
            if let Some(s) = sessions.0.get(pane) {
                return Some(s.clone());
            }
            if sessions
                .1
                .get(pane)
                .is_some_and(|t| t.elapsed() < Duration::from_secs(1))
            {
                return None;
            }
        }
        let rows = self
            .backend
            .tm(&["list-panes", "-a", "-F", "#{pane_id} #{session_id}"])
            .ok()?;
        let map: HashMap<String, String> = rows
            .lines()
            .filter_map(|l| l.split_once(' '))
            .map(|(p, s)| (p.to_string(), s.to_string()))
            .collect();
        let found = map.get(pane).cloned();
        let mut sessions = lock(&self.sessions);
        sessions
            .1
            .retain(|_, t| t.elapsed() < Duration::from_secs(1));
        if found.is_none() {
            sessions.1.insert(pane.to_string(), Instant::now());
        }
        sessions.0 = map;
        found
    }

    /// The ready client of the pane's session. None while it starts, or when it cannot.
    fn client_for(self: &Arc<Self>, pane: &str) -> Option<Arc<Client>> {
        let session = self.session_of(pane)?;
        let mut clients = lock(&self.clients);
        if let Some(c) = clients.get(&session) {
            if c.alive.load(Ordering::Relaxed) {
                *lock(&c.used) = Instant::now();
                return c.ready.load(Ordering::Relaxed).then(|| c.clone());
            }
            clients.remove(&session);
        }
        if lock(&self.wait_until).is_some_and(|t| Instant::now() < t) {
            return None;
        }
        match self.connect(&session) {
            Ok(c) => {
                clients.insert(session, c);
            }
            Err(e) => self.failed(&format!("cannot start for {session}: {e:#}")),
        }
        None
    }

    fn failed(&self, why: &str) {
        let wait = env_secs("PCTL_CONTROL_RETRY_SECS", RETRY_AFTER);
        *lock(&self.wait_until) = Some(Instant::now() + wait);
        crate::append_capped(
            &self.backend.state.join("tmux-control.log"),
            &format!("{}\t{why}", crate::utc_now()),
            LOG_CAP,
        );
    }

    fn connect(self: &Arc<Self>, session: &str) -> Result<Arc<Client>> {
        let mut cmd = self.backend.tmux_cmd();
        let mut child = cmd
            .args([
                "-C",
                "attach",
                "-t",
                session,
                "-f",
                if self.command_only {
                    "ignore-size,no-output"
                } else {
                    "ignore-size"
                },
            ])
            .args(self.command_only.then_some("-E"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("cannot run tmux")?;
        let stdin = child.stdin.take().context("no stdin")?;
        let stdout = child.stdout.take().context("no stdout")?;
        let client = Arc::new(Client {
            session: session.to_string(),
            input: Mutex::new((stdin, VecDeque::new())),
            child: Mutex::new(Some(child)),
            alive: AtomicBool::new(true),
            ready: AtomicBool::new(false),
            used: Mutex::new(Instant::now()),
        });
        let (me, c) = (self.clone(), client.clone());
        thread::spawn(move || me.reader(&c, stdout));
        // The first answer says the attach worked.
        let probe = client
            .send("display-message -p ok")
            .context("the connection closed at once")?;
        let (me, c) = (self.clone(), client.clone());
        thread::spawn(move || match probe.recv_timeout(REPLY_WITHIN) {
            Ok((true, _)) => {
                // tmux before 3.2 refuses it; pane ends are then seen by the slow list only.
                if !me.command_only {
                    let _ = c.send(&format!(
                    "refresh-client -B '{PANE}:%*:#{{pane_dead}} #{{pane_pid}} #{{@pctl_run}} #{{@pctl_agent}} #{{@pctl_project}} #{{?#{{@pctl_shell}},#{{pane_current_command}},}}'"
                    ));
                }
                c.ready.store(true, Ordering::Relaxed);
            }
            _ => {
                c.kill();
                me.failed(&format!("no answer from the client of {}", c.session));
            }
        });
        Ok(client)
    }

    fn reader(&self, client: &Client, stdout: std::process::ChildStdout) {
        let mut input = BufReader::new(stdout);
        let mut parser = Parser::default();
        let mut raw = vec![];
        loop {
            raw.clear();
            match input.read_until(b'\n', &mut raw) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            match parser.feed(&String::from_utf8_lossy(&raw)) {
                Some(Item::Output(pane)) => self.output(client, &pane),
                Some(Item::Reply { ok, body }) => {
                    let mut input = lock(&client.input);
                    let done = match input.1.front_mut() {
                        Some(w) if w.until.as_deref().is_some_and(|m| body.trim() != m) => {
                            w.ok &= ok;
                            w.body.push(body);
                            None
                        }
                        Some(w) => {
                            let ok = w.ok && ok;
                            let body = if w.until.is_some() {
                                w.body.join("\n")
                            } else {
                                body
                            };
                            Some((ok, body))
                        }
                        None => None,
                    };
                    if let Some(answer) = done
                        && let Some(w) = input.1.pop_front()
                    {
                        let _ = w.tx.send(answer);
                    }
                }
                Some(Item::Changed) => self.changed(),
                Some(Item::Exit) => break,
                None => {}
            }
        }
        client.kill();
        // The owner ended its clients on purpose: nothing changed that a watcher must re-read.
        if self.closing.load(Ordering::Relaxed) {
            return;
        }
        // Its panes' output no longer reaches us: whatever happened is read by a full list.
        self.changed();
        // A session that was closed ends its client without anything being wrong.
        let gone = self
            .backend
            .tm(&["list-sessions", "-F", "#{session_id}"])
            .is_ok_and(|rows| !rows.lines().any(|s| s == client.session));
        if !gone {
            self.failed(&format!("the client of {} ended", client.session));
        }
    }

    fn changed(&self) {
        let f = lock(&self.on_changed).clone();
        if let Some(f) = f {
            f();
        }
    }

    /// A pane wrote: pause it (what it writes until the next read is dropped), and tell the
    /// watcher if it reads this pane, and the status watcher if it follows it.
    fn output(&self, client: &Client, pane: &str) {
        if self.command_only {
            return;
        }
        if self
            .set_paused(pane, true, |command| client.send(command))
            .is_none()
        {
            return;
        }
        if lock(&self.watched).contains(pane) {
            let f = lock(&self.on_dirty).clone();
            if let Some(f) = f {
                f(pane);
            }
        }
        if lock(&self.tracked).contains_key(pane) {
            let f = lock(&self.on_status).clone();
            if let Some(f) = f {
                f(pane);
            }
        }
    }

    fn set_paused<T>(&self, pane: &str, pause: bool, send: impl FnOnce(&str) -> T) -> Option<T> {
        let mut paused = lock(&self.paused);
        let changed = if pause {
            paused.insert(pane.to_string())
        } else {
            paused.remove(pane)
        };
        changed.then(|| {
            send(&format!(
                "refresh-client -A '{pane}:{}'",
                if pause { "pause" } else { "continue" }
            ))
        })
    }

    /// A pane's colored screen and title, read over its session's connection, as `session list`
    /// reads them. The pane is continued first, so its next output is reported again. None when
    /// it has no ready client or no reply came: read it the other way then.
    pub fn status_frame(self: &Arc<Self>, pane: &str) -> Option<Result<(String, String)>> {
        let client = self.client_for(pane)?;
        if let Some(sent) = self.set_paused(pane, false, |command| client.send(command)) {
            sent?;
        }
        let capture = client.send(&format!("capture-pane -p -e -t {pane}"))?;
        let title = client.send(&format!("display-message -p -t {pane} '#{{pane_title}}'"))?;
        let deadline = Instant::now() + REPLY_WITHIN;
        let wait = |rx: &mpsc::Receiver<(bool, String)>| {
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        };
        let (Ok(capture), Ok(title)) = (wait(&capture), wait(&title)) else {
            client.kill();
            self.failed("no reply to a status read");
            return None;
        };
        Some(match (capture, title) {
            ((true, raw), (true, title)) => Ok((raw, title)),
            ((false, why), _) | (_, (false, why)) => Err(anyhow::anyhow!("tmux: {why}")),
        })
    }

    /// The screens of live panes, read over the connection: `(pane, run, height)` in, one answer
    /// each out, as `bridge::read_screens` does. None when the panes have no ready client; read
    /// them the other way then.
    pub fn read_screens(
        self: &Arc<Self>,
        cells: &[(&str, &str, u16)],
    ) -> Option<Vec<Result<Option<Screen>>>> {
        let cells: Vec<_> = cells
            .iter()
            .map(|&(pane, run, _)| (pane, run, ""))
            .collect();
        self.read(&cells, false)
    }

    /// A screen scrolled back, read over the connection as `read_screens` reads live ones: the
    /// rows `range` as `capture-pane -S/-E` takes them (`bridge::scroll_range`). None when the
    /// pane has no ready client.
    pub fn read_scrolled(
        self: &Arc<Self>,
        pane: &str,
        run: &str,
        range: (i64, i64),
    ) -> Option<Result<Option<Screen>>> {
        let rows = format!(" -S {} -E {}", range.0, range.1);
        self.read(&[(pane, run, &rows)], false)?.pop()
    }

    /// The phone's joined history, with the same run check as every other screen read.
    pub fn read_joined(self: &Arc<Self>, pane: &str, run: &str) -> Option<Result<Option<Screen>>> {
        self.read(&[(pane, run, " -S -60")], true)?.pop()
    }

    fn read(
        self: &Arc<Self>,
        // (pane, run, the rows' `capture-pane` arguments: none for the live screen)
        cells: &[(&str, &str, &str)],
        joined: bool,
    ) -> Option<Vec<Result<Option<Screen>>>> {
        let mut waits = vec![];
        let mut clients = vec![];
        for (pane, _, rows) in cells {
            // Pause and continue belong to the client that gets the output of the pane, so the
            // pane is continued and read over its own session's client.
            let client = self.client_for(pane)?;
            if let Some(sent) = self.set_paused(pane, false, |command| client.send(command)) {
                sent?;
            }
            let capture = client.send(&format!(
                "capture-pane -p -e {} -t {pane}{rows}",
                if joined { "-J" } else { "-N" }
            ))?;
            let fields = client.send(&format!(
                "display-message -p -t {pane} '{}'",
                CURSOR_FORMAT.replace('\'', "")
            ))?;
            waits.push((capture, fields));
            clients.push(client);
        }
        let deadline = Instant::now() + REPLY_WITHIN;
        let wait = |rx: &mpsc::Receiver<(bool, String)>| {
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        };
        let mut out = vec![];
        for (((_, run, _), (capture, fields)), client) in cells.iter().zip(waits).zip(&clients) {
            let (Ok(capture), Ok(fields)) = (wait(&capture), wait(&fields)) else {
                client.kill();
                self.failed("no reply to a read");
                return None;
            };
            out.push(match (capture, fields) {
                ((true, body), (true, last)) => Ok(screen_from(&body, &last, run)),
                ((true, _), (false, why)) | ((false, why), _) if why.contains("can't find") => {
                    Ok(None)
                }
                ((true, _), (false, why)) | ((false, why), _) => {
                    Err(anyhow::anyhow!("tmux: {why}"))
                }
            });
        }
        Some(out)
    }

    /// Run one tmux command line over the connection of the pane's session. None: there is no
    /// ready client, nothing was sent, and the caller runs it itself. After it was sent the answer
    /// is the command's own (an error when none came: whether it ran is then unknown).
    pub fn command(self: &Arc<Self>, pane: &str, line: &str) -> Option<Result<String>> {
        let client = self.client_for(pane)?;
        self.run(&client, line)
    }

    /// Run one command line over any ready client: a command that names its target, or a
    /// server-wide one. None: there is no ready client (nothing was sent).
    pub fn command_any(self: &Arc<Self>, line: &str) -> Option<Result<String>> {
        let client = lock(&self.clients)
            .values()
            .find(|c| c.alive.load(Ordering::Relaxed) && c.ready.load(Ordering::Relaxed))
            .cloned()?;
        self.run(&client, line)
    }

    /// From now on this process's read-only tmux commands to this server go over these
    /// connections while one is ready (`backend::tmux::connect`). Only a weak reference is kept.
    pub fn serve(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        crate::backend::connect(
            self.backend.state.join("tmux.sock"),
            Arc::new(move |line: &str| me.upgrade()?.command_any(line)),
        );
    }

    fn run(self: &Arc<Self>, client: &Arc<Client>, line: &str) -> Option<Result<String>> {
        let mark = format!("pctl-end-{}", self.marks.fetch_add(1, Ordering::Relaxed));
        let rx = match client.send_until(line, Some(mark))? {
            Ok(rx) => rx,
            Err(error) => return Some(Err(error)),
        };
        let within = if self.command_only {
            INPUT_REPLY_WITHIN
        } else {
            REPLY_WITHIN
        };
        Some(match rx.recv_timeout(within) {
            Ok((true, body)) => Ok(body),
            Ok((false, why)) => Err(anyhow::anyhow!("tmux: {why}")),
            Err(_) => {
                client.kill();
                self.failed("no reply to a command");
                Err(anyhow::anyhow!(
                    "outcome_unknown: no reply from tmux; do not repeat it"
                ))
            }
        })
    }

    /// Detach the clients of sessions nobody has read for a while and no tracked or kept pane is in.
    pub fn sweep(&self) {
        let followed: HashSet<String> = {
            let sessions = lock(&self.sessions);
            let kept = lock(&self.kept);
            lock(&self.tracked)
                .keys()
                .chain(kept.iter())
                .filter_map(|p| sessions.0.get(p).cloned())
                .collect()
        };
        let mut clients = lock(&self.clients);
        clients.retain(|session, c| {
            let keep = followed.contains(session) || lock(&c.used).elapsed() < idle_after();
            if !keep {
                c.kill();
            }
            keep
        });
    }

    /// How many clients are attached.
    pub fn clients(&self) -> usize {
        lock(&self.clients)
            .values()
            .filter(|c| c.alive.load(Ordering::Relaxed))
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pause_racing_with_continue_keeps_the_wire_and_pause_state_in_agreement() {
        use std::cell::{Cell, RefCell};
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path().join("state"), "tmux".into()).unwrap();
        let control = Control::new(&core);
        lock(&control.paused).insert("%0".into());
        let wire = RefCell::new(vec![]);
        let deferred = Cell::new(false);
        control.set_paused("%0", false, |command| {
            // Schedule the competing output at the gap between the state change and write,
            // if the transition allows it. Otherwise it runs when this command completes.
            match control.paused.try_lock() {
                Ok(guard) => {
                    drop(guard);
                    control.set_paused("%0", true, |line| {
                        wire.borrow_mut().push(line.to_string());
                    });
                }
                Err(std::sync::TryLockError::WouldBlock) => deferred.set(true),
                Err(error) => panic!("{error}"),
            }
            wire.borrow_mut().push(command.to_string());
        });
        if deferred.get() {
            control.set_paused("%0", true, |line| {
                wire.borrow_mut().push(line.to_string());
            });
        }
        let wire = wire.into_inner();
        let paused_on_wire = wire.last().unwrap().ends_with(":pause'");
        assert_eq!(
            lock(&control.paused).contains("%0"),
            paused_on_wire,
            "{wire:?}"
        );
    }

    fn feed(lines: &[&str]) -> Vec<Item> {
        let mut p = Parser::default();
        lines.iter().filter_map(|l| p.feed(l)).collect()
    }

    #[test]
    fn a_reply_block_is_one_reply_and_tmuxs_own_block_is_none() {
        let items = feed(&[
            "%begin 1700000000 1 0",
            "%end 1700000000 1 0",
            "%session-changed $0 s",
            "%begin 1700000000 2 1",
            "row one",
            "",
            "%end 1700000000 2 1",
        ]);
        assert_eq!(
            items,
            [Item::Reply {
                ok: true,
                body: "row one\n".into()
            }]
        );
    }

    #[test]
    fn an_error_block_is_a_failed_reply() {
        let items = feed(&["%begin 1 5 1", "can't find pane: %9", "%error 1 5 1"]);
        assert_eq!(
            items,
            [Item::Reply {
                ok: false,
                body: "can't find pane: %9".into()
            }]
        );
    }

    #[test]
    fn output_between_the_lines_of_a_block_is_text_and_after_it_a_notification() {
        // A screen row can look like anything, a notification or the end of another block.
        let items = feed(&[
            "%begin 1 7 1",
            "%output %1 not a notification",
            "%end 1 8 1",
            "%error 2 7 1",
            "%end 1 7 1",
            "%output %3 \\033[1mhi\\015\\012",
            "%extended-output %4 0 : x",
            "%exit",
        ]);
        assert_eq!(
            items,
            [
                Item::Reply {
                    ok: true,
                    body: "%output %1 not a notification\n%end 1 8 1\n%error 2 7 1".into()
                },
                Item::Output("%3".into()),
                Item::Output("%4".into()),
                Item::Exit,
            ]
        );
    }

    #[test]
    fn a_command_with_a_line_break_is_never_sent() {
        let mut child = crate::child_command("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("cat");
        let client = Client {
            session: "$0".into(),
            input: Mutex::new((child.stdin.take().expect("stdin"), VecDeque::new())),
            child: Mutex::new(Some(child)),
            alive: AtomicBool::new(true),
            ready: AtomicBool::new(true),
            used: Mutex::new(Instant::now()),
        };
        for hostile in ["a\nrun-shell x", "a\rb", "a\0b", "if-shell -F x 'y\nz'"] {
            assert!(client.send(hostile).is_none(), "{hostile:?}");
            assert!(client.send_until(hostile, Some("m".into())).is_none());
        }
        assert!(
            lock(&client.input).1.is_empty(),
            "nothing waits for a reply"
        );
        assert!(client.send("display-message -p ok").is_some());
    }

    fn partial_writer(receipt: &std::path::Path) -> Arc<Client> {
        let mut child = crate::child_command("/bin/sh")
            .args(["-c", "dd bs=1 count=64 of=\"$1\" 2>/dev/null", "fixture"])
            .arg(receipt)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("partial reader");
        Arc::new(Client {
            session: "$0".into(),
            input: Mutex::new((child.stdin.take().expect("stdin"), VecDeque::new())),
            child: Mutex::new(Some(child)),
            alive: AtomicBool::new(true),
            ready: AtomicBool::new(true),
            used: Mutex::new(Instant::now()),
        })
    }

    #[test]
    fn partial_control_write_never_allows_mutation_fallback() {
        let dir = tempfile::Builder::new()
            .prefix("pctl-write-")
            .tempdir_in("/tmp")
            .unwrap();
        let core = Core::new(dir.path().join("s"), "tmux".into()).unwrap();
        let control = Control::new(&core);
        lock(&control.sessions).0.insert("%0".into(), "$0".into());
        for command in [
            "send-keys -t %0 -l x",
            "paste-buffer -p -d -b fixture -t %0",
            "send-keys -t %0 Enter",
            "kill-pane -t %0",
            "new-window -d",
        ] {
            let receipt = dir.path().join("receipt");
            let client = partial_writer(&receipt);
            lock(&control.clients).insert("$0".into(), client.clone());
            let line = format!("{command}{}", " ".repeat(4 * 1024 * 1024));
            let answer = control.command("%0", &line);
            let bytes = std::fs::read(&receipt).unwrap();
            assert_eq!(bytes.len(), 64);
            assert!(bytes.starts_with(command.as_bytes()));
            let error = answer
                .expect("a partial write must not select process fallback")
                .expect_err("a partial write cannot confirm completion");
            assert!(error.to_string().starts_with("outcome_unknown:"), "{error}");
            assert!(
                error.to_string().contains("control write failed"),
                "{error}"
            );
            assert!(!client.alive.load(Ordering::Relaxed));
            assert!(lock(&client.child).is_none(), "the child was reaped");
            assert!(lock(&client.input).1.is_empty());
        }
        let receipt = dir.path().join("read-receipt");
        let client = partial_writer(&receipt);
        assert!(client.send(&"x".repeat(4 * 1024 * 1024)).is_none());
        assert_eq!(std::fs::read(receipt).unwrap().len(), 64);
    }

    #[test]
    fn other_notifications_and_lines_are_ignored() {
        assert!(
            feed(&[
                "%window-renamed @0 bash",
                "%layout-change @0 b67d,100x24,0,0,0",
                "%pause %2",
                "stray text",
                "%continue %2",
            ])
            .is_empty()
        );
    }

    #[test]
    fn windows_sessions_and_ended_panes_are_a_change_other_subscriptions_are_not() {
        let items = feed(&[
            "%window-add @3",
            "%window-close @1",
            "%unlinked-window-close @2",
            "%sessions-changed",
            "%subscription-changed pctl-pane $0 @0 0 %0 : 1 4242 run agent project",
            "%subscription-changed someone-else $0 @0 0 %0 : 1",
            "%window-renamed @0 bash",
            "%begin 1 4 1",
            "%window-close @9",
            "%end 1 4 1",
        ]);
        assert_eq!(
            items,
            [
                Item::Changed,
                Item::Changed,
                Item::Changed,
                Item::Changed,
                Item::Changed,
                Item::Reply {
                    ok: true,
                    body: "%window-close @9".into()
                },
            ]
        );
    }

    #[test]
    fn crlf_and_a_trailing_newline_do_not_matter() {
        let items = feed(&["%begin 1 9 1\r\n", "ok\r\n", "%end 1 9 1\r\n"]);
        assert_eq!(
            items,
            [Item::Reply {
                ok: true,
                body: "ok".into()
            }]
        );
    }
}
