//! The remote bridge and its client. `pctl bridge` serves JSON lines on stdin and stdout; `Remote`
//! is the client the app uses to drive the bridges of other computers. The tmux-level pieces the
//! app shows an agent with (read a screen, type, paste, act, list) live here once: the app calls
//! them for its own computer and a bridge calls them for the app of another. Nothing here starts a
//! tmux server or the pctl app.
use crate::{
    Core,
    app::term::unbase64,
    clipboard::{self, MAX_IMAGE},
};
mod follow;
pub(crate) mod watch;
use crate::action::{Action, Actor, Kind, Via, do_action};
use crate::control;
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Stdio},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicI32, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// One request line, and one answer line, are each at most this long.
const MAX_LINE: usize = 1 << 20;
/// The text of a document sent in one answer (escapes and the questions share the line).
const DOC_TEXT_CAP: u64 = 600_000;
/// The hello must arrive this quickly, and one answer within `ANSWER`.
const HELLO_WITHIN: Duration = Duration::from_secs(10);
const ANSWER_WITHIN: Duration = Duration::from_secs(5);
pub(crate) const CURSOR_FORMAT: &str = "#{cursor_x} #{cursor_y} #{cursor_flag} #{pane_width} #{pane_height} #{history_size} #{alternate_on} #{mouse_any_flag} #{mouse_sgr_flag} #{@pctl_run}";

/// `pctl bridge` (hidden): answer requests on stdin with one JSON object per line on stdout, until
/// stdin closes. The hello goes out first, unasked, so a client knows who answered.
pub fn run(core: &Core) -> Result<()> {
    let actor = Actor::from_env(core);
    actor.require_session(core)?;
    let in_pane = matches!(actor, Actor::Shell) && crate::app::agent_caller(core);
    let actor = actor.at_bridge(in_pane);
    core.sweep_temps();
    crate::view::export_env(core);
    let _output = NonblockingStdout::new()?;
    if std::env::var("PCTL_BRIDGE_READ_ONLY").as_deref() == Ok("1") {
        return conversation_bridge(core, &actor);
    }
    let executable = crate::exe_stamp();
    let send = emit;
    send(hello(core))?;
    let stdin = std::io::stdin();
    let mut input = BufReader::new(BridgeInput {
        reader: stdin.lock(),
    });
    // The size this bridge last asked each pane for, and when. An app that names itself is
    // sized only while it is the active one; an older app once per change (`fit_once`).
    let mut asked = Asked::new();
    let mut clip = Clip::new(core);
    let control = control::Control::new(core);
    // The bridge's own tmux queries go over the control connections too.
    control.serve();
    let watch = watch::Watch::new(
        control.clone(),
        Box::new(|ev| {
            let _ = emit(ev);
        }),
    );
    let follow = follow::Follow::start(control.clone());
    // Every way out of the bridge (end, error, panic, signal) ends its tmux control clients: one
    // left attached and unread makes tmux stop reading the panes of its session.
    let shutdown = Shutdown::install(control.clone(), watch.clone());
    let mut lists: Vec<thread::JoinHandle<std::io::Result<()>>> = vec![];
    // The page a viewer works in (`page_live`): its asks wait for a picture, so they go on a thread.
    let served = crate::app::live::Served::default();
    let mut layouts = LayoutPush::default();
    let result = (|| -> Result<()> {
        loop {
            if STOP_SIGNAL.load(Ordering::Relaxed) != 0 {
                break;
            }
            if let Some((path, len, modified)) = &executable
                && crate::exe_meta(path) != Some((*len, *modified))
            {
                break;
            }
            for ev in layouts.tick(core) {
                emit(ev)?;
            }
            if input.buffer().is_empty() && !input_available(input.get_ref().reader.as_raw_fd())? {
                continue;
            }
            let Some((line, over)) = next_line(&mut input)? else {
                break;
            };
            if STOP_SIGNAL.load(Ordering::Relaxed) != 0 {
                break;
            }

            let (id, result) = if over {
                (None, Err(anyhow!("line over 1 MiB")))
            } else {
                match serde_json::from_str::<Value>(&line) {
                    Err(_) => (None, Err(anyhow!("invalid json"))),
                    Ok(req) => match req.get("id").and_then(Value::as_u64) {
                        None => (None, Err(anyhow!("request needs a numeric id"))),
                        // A list checks every agent's process (~0.1 s with 30 agents); screens and keys
                        // must not wait behind it. The client keeps one list in flight.
                        Some(id) if req["op"] == "list" => {
                            let (core, follow) = (core.clone(), follow.clone());
                            lists.retain(|h| !h.is_finished());
                            let have = req["done_have"].as_str().map(String::from);
                            lists.push(thread::spawn(move || {
                                send(answer(Some(id), follow.list(&core, have.as_deref())))
                            }));
                            continue;
                        }
                        Some(id) if req["op"] == "page_live" => {
                            let (core, served) = (core.clone(), served.clone());
                            thread::spawn(move || {
                                send(answer(
                                    Some(id),
                                    crate::app::live::serve(&core, &served, &req),
                                ))
                            });
                            continue;
                        }
                        Some(id) => {
                            let caller =
                                actor.on_device(req["device"].as_str().unwrap_or("app").into());
                            (
                                Some(id),
                                op_as(core, &req, &mut asked, &mut clip, &watch, &caller),
                            )
                        }
                    },
                }
            };
            send(answer(id, result))?;
        }
        Ok(())
    })();
    // A client that closes or upgrades right after asking still gets its list.
    for h in lists {
        let _ = h.join();
    }
    drop(shutdown);
    core.leave_app("")?;
    let signal = STOP_SIGNAL.swap(0, Ordering::Relaxed);
    if signal != 0 {
        // SAFETY: the default disposition of the signal that ended the bridge, raised once more so
        // its parent sees how it ended.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    }
    result
}

static STOP_SIGNAL: AtomicI32 = AtomicI32::new(0);
/// Whether stdout still takes lines. Closed once, before the control clients end, so the last
/// answer is out and nothing that a closing client sets off reaches stdout.
static OUTPUT_OPEN: Mutex<bool> = Mutex::new(true);

extern "C" fn request_stop(signal: libc::c_int) {
    STOP_SIGNAL.store(signal, Ordering::Relaxed);
}

struct Shutdown {
    control: Arc<control::Control>,
    watch: Arc<watch::Watch>,
    signals: Vec<(libc::c_int, libc::sighandler_t)>,
}
impl Shutdown {
    fn install(control: Arc<control::Control>, watch: Arc<watch::Watch>) -> Self {
        let mut signals = vec![];
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: the handler only stores a lock-free atomic; Drop restores each old handler.
            let previous =
                unsafe { libc::signal(signal, request_stop as *const () as libc::sighandler_t) };
            if previous == libc::SIG_ERR {
                continue;
            }
            if signal == libc::SIGHUP && previous == libc::SIG_IGN {
                // SAFETY: restore the inherited disposition returned for this valid signal.
                unsafe { libc::signal(signal, previous) };
                continue;
            }
            signals.push((signal, previous));
        }
        Shutdown {
            control,
            watch,
            signals,
        }
    }
}
impl Drop for Shutdown {
    fn drop(&mut self) {
        *OUTPUT_OPEN.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.watch.stop();
        self.control.close();
        for (signal, previous) in self.signals.drain(..) {
            // SAFETY: these are the signal handlers returned by this guard's successful installs.
            unsafe { libc::signal(signal, previous) };
        }
    }
}

struct NonblockingStdout(libc::c_int);
impl NonblockingStdout {
    fn new() -> std::io::Result<Self> {
        std::io::stdout().flush()?;
        // SAFETY: stdout is an inherited descriptor; fcntl neither retains nor owns it.
        let flags = unsafe { libc::fcntl(libc::STDOUT_FILENO, libc::F_GETFL) };
        // SAFETY: F_SETFL changes only the status flags of the same inherited descriptor.
        if flags == -1
            || unsafe { libc::fcntl(libc::STDOUT_FILENO, libc::F_SETFL, flags | libc::O_NONBLOCK) }
                == -1
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self(flags))
    }
}
impl Drop for NonblockingStdout {
    fn drop(&mut self) {
        // SAFETY: restore the flags read from this inherited descriptor before bridge output.
        unsafe { libc::fcntl(libc::STDOUT_FILENO, libc::F_SETFL, self.0) };
    }
}

pub(crate) const CONVERSATION_READ: &str = "conversation_read_v1";

// This connection has no layout, control or follow subscriptions. Waiting on stdin lets a
// listener retain its transcript readers without turning idle phone pages into bridge pollers.
fn conversation_bridge(core: &Core, actor: &Actor) -> Result<()> {
    let result = (|| -> Result<()> {
        let mut greeting = hello(core);
        greeting["caps"] = json!([
            "web_session",
            "expected_session",
            CONVERSATION_READ,
            crate::web::prompt_receipts::CAPABILITY
        ]);
        emit(greeting)?;
        let executable = crate::exe_stamp();
        let stdin = std::io::stdin();
        let mut input = BufReader::new(stdin.lock());
        while let Some((line, over)) = next_line(&mut input)? {
            if let Some((path, len, modified)) = &executable
                && crate::exe_meta(path) != Some((*len, *modified))
            {
                break;
            }
            let parsed = if over {
                Err(anyhow!("line over 1 MiB"))
            } else {
                serde_json::from_str::<Value>(&line).map_err(|_| anyhow!("invalid json"))
            };
            let (id, result) = match parsed {
                Err(error) => (None, Err(error)),
                Ok(req) => match req.get("id").and_then(Value::as_u64) {
                    None => (None, Err(anyhow!("request needs a numeric id"))),
                    Some(id) => (
                        Some(id),
                        (|| {
                            ensure!(
                                req["op"] == "web_session" && req["route"] == "/api/conversation",
                                "conversation-only bridge"
                            );
                            web_session(core, &req, actor, true)
                        })(),
                    ),
                },
            };
            emit(answer(id, result))?;
        }
        Ok(())
    })();
    crate::conversation::clear_cache();
    result
}

fn web_session(core: &Core, req: &Value, actor: &Actor, stable_generation: bool) -> Result<Value> {
    let route = req
        .get("route")
        .and_then(Value::as_str)
        .context("missing route")?;
    ensure!(
        crate::web::mobile::SESSION_ROUTES.contains(&route),
        "unsupported session route"
    );
    let mut body = req["body"].clone();
    body.as_object_mut()
        .context("request must be an object")?
        .remove("machine");
    let device = req["device"].as_str().unwrap_or("remote");
    let caller = match actor {
        Actor::Person { .. } => Actor::Person {
            device: format!("phone:{device}"),
        },
        actor => actor.clone(),
    };
    let (status, mut body) = crate::web::api_as(
        core,
        route,
        &serde_json::to_vec(&body)?,
        req["allow_shell"] == true && crate::web::docs::Config::load().allow_shell,
        None,
        device,
        &caller,
    );
    // Older listeners use one bridge per request and cannot retain a generation's lifetime.
    if !stable_generation && let Some(body) = body.as_object_mut() {
        body.remove("generation");
    }
    Ok(json!({"status":status,"body":body}))
}

/// The `layout` event: when a project's layout changed here, whoever changed it (an app over
/// another bridge, the app on this computer, an older app's whole-document write), the app at the
/// other end hears it with the operations since it last heard, or `reset` when it should take the
/// document again. Looked at on every pass of the loop (at least every 250 ms) by the time of the
/// layout folder, which a write's rename moves: one `stat` when nothing changed.
#[derive(Default)]
pub(crate) struct LayoutPush {
    seqs: Option<HashMap<String, u64>>,
    stamp: Option<std::time::SystemTime>,
    /// When the layouts were last read.
    looked: Option<std::time::SystemTime>,
}
impl LayoutPush {
    /// The events to send now.
    pub(crate) fn tick(&mut self, core: &Core) -> Vec<Value> {
        let stamp = std::fs::metadata(core.state.join("layout"))
            .and_then(|m| m.modified())
            .ok();
        // A coarse file clock (10 ms on some Linux kernels) gives writes inside one tick the same
        // time, so an unchanged time is trusted only once it was clearly older than the last look
        // (git's rule for racy index entries); until then the layouts are read again.
        let settled = match (stamp, self.looked) {
            (None, _) => true,
            (Some(s), Some(l)) => l
                .duration_since(s)
                .is_ok_and(|d| d > Duration::from_secs(1)),
            (Some(_), None) => false,
        };
        if self.seqs.is_some() && stamp == self.stamp && settled {
            return vec![];
        }
        self.stamp = stamp;
        self.looked = Some(std::time::SystemTime::now());
        let now: HashMap<String, u64> =
            serde_json::from_value(core.layout_seqs_by_id()).unwrap_or_default();
        // The first look only learns where things stand.
        let Some(before) = self.seqs.replace(now.clone()) else {
            return vec![];
        };
        let mut events = vec![];
        for (id, seq) in now {
            let was = before.get(&id).copied().unwrap_or(0);
            if seq <= was {
                continue;
            }
            let mut ev = json!({"ev": "layout", "project_id": id, "seq": seq});
            match core
                .layout_since(&id, was)
                .ok()
                .and_then(|v| v.get("ops").cloned())
            {
                Some(ops) if ops.as_array().is_some_and(|o| o.len() <= 64) => ev["ops"] = ops,
                _ => ev["reset"] = json!(true),
            }
            events.push(ev);
        }
        events
    }
}

struct BridgeInput<R> {
    reader: R,
}
impl<R: Read + AsRawFd> Read for BridgeInput<R> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        while STOP_SIGNAL.load(Ordering::Relaxed) == 0 {
            if input_available(self.reader.as_raw_fd())? {
                return self.reader.read(bytes);
            }
        }
        Ok(0)
    }
}

// Poll during incomplete requests too; an already dispatched operation still finishes normally.
fn input_available(fd: std::os::raw::c_int) -> std::io::Result<bool> {
    #[repr(C)]
    struct PollFd {
        fd: std::os::raw::c_int,
        events: std::os::raw::c_short,
        revents: std::os::raw::c_short,
    }
    #[cfg(target_os = "macos")]
    type Nfds = std::os::raw::c_uint;
    #[cfg(not(target_os = "macos"))]
    type Nfds = std::os::raw::c_ulong;
    unsafe extern "C" {
        fn poll(fds: *mut PollFd, count: Nfds, timeout: std::os::raw::c_int)
        -> std::os::raw::c_int;
    }
    let mut p = PollFd {
        fd,
        events: 1,
        revents: 0,
    }; // POLLIN; hangup/error also wake the reader.
    // SAFETY: one initialized pollfd is live for the call; poll neither retains nor owns it.
    match unsafe { poll(&mut p, 1, 250) } {
        -1 => {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(error)
            }
        }
        n => Ok(n > 0),
    }
}

/// Serialize whole lines without buffering. A stalled reader may delay output until a signal,
/// but cannot trap shutdown behind a blocking write or a buffered flush.
fn emit(line: Value) -> std::io::Result<()> {
    let text = format!("{line}\n");
    let mut open = OUTPUT_OPEN.lock().unwrap_or_else(|e| e.into_inner());
    if !*open {
        return Ok(());
    }
    let mut remaining = text.as_bytes();
    while !remaining.is_empty() {
        // SAFETY: remaining is live for the call; stdout is nonblocking for the bridge's lifetime.
        let written = unsafe {
            libc::write(
                libc::STDOUT_FILENO,
                remaining.as_ptr().cast(),
                remaining.len(),
            )
        };
        if written > 0 {
            remaining = &remaining[written as usize..];
            continue;
        }
        if written == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        let error = std::io::Error::last_os_error();
        match error.kind() {
            std::io::ErrorKind::Interrupted => continue,
            std::io::ErrorKind::WouldBlock => {
                if STOP_SIGNAL.load(Ordering::Relaxed) != 0 {
                    // A healthy pipe finishes the last reply above. An unread pipe cannot flush;
                    // close the gate so no later line follows a possibly incomplete one.
                    *open = false;
                    return Ok(());
                }
                let mut fd = libc::pollfd {
                    fd: libc::STDOUT_FILENO,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                // SAFETY: one initialized pollfd is live for the bounded call.
                if unsafe { libc::poll(&mut fd, 1, 250) } == -1 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() != std::io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
            _ => return Err(error),
        }
    }
    Ok(())
}

/// One request. The run check happens before anything is touched.
pub(crate) fn op(
    core: &Core,
    req: &Value,
    asked: &mut Asked,
    clip: &mut Clip,
    watch: &Arc<watch::Watch>,
) -> Result<Value> {
    op_as(core, req, asked, clip, watch, &person_of(req))
}

fn op_as(
    core: &Core,
    req: &Value,
    asked: &mut Asked,
    clip: &mut Clip,
    watch: &Arc<watch::Watch>,
    actor: &Actor,
) -> Result<Value> {
    let text = |name: &str| -> Result<&str> {
        req.get(name)
            .and_then(Value::as_str)
            .with_context(|| format!("missing {name}"))
    };
    match req
        .get("op")
        .and_then(Value::as_str)
        .context("missing op")?
    {
        "view" => {
            let runs: Vec<String> = serde_json::from_value(req["runs"].clone())?;
            ensure!(runs.len() <= 256, "too many viewed runs");
            core.set_app_viewed(&runs, viewer_of(req)?, req["input_recorded_first"] == true)?;
            Ok(json!({"viewed":runs.len()}))
        }
        "focus" => {
            core.set_app_focus(
                req.get("clear")
                    .and_then(Value::as_bool)
                    .map_or(Some(req), |_| None),
                viewer_of(req)?,
            )?;
            Ok(json!({}))
        }
        "list" => list_with(core, req["done_have"].as_str()),
        // The machines this computer uses, for the person's other devices to add (`fleet`).
        "fleet" => {
            let mut reply = crate::machine::roster()?;
            reply["machine_id"] = json!(core.machine_id().ok());
            reply["host"] = json!(hostname());
            Ok(reply)
        }
        // What older apps send; newer ones use the act.
        "doc_read" => act_as(
            core,
            actor,
            &json!({"action": "doc_read", "doc": text("doc")?}),
        ),
        "layout_get" => core.layout_get(
            text("project")?,
            req.get("have").and_then(Value::as_u64).unwrap_or(0),
        ),
        // Newer apps write only a first document; a later one is an older app's, named by where
        // its ssh came from.
        "layout_put" => core.layout_put(
            text("project")?,
            req.get("base").and_then(Value::as_u64).unwrap_or(0),
            req.get("doc").context("missing doc")?,
            &format!(
                "old:{}",
                std::env::var("SSH_CONNECTION")
                    .unwrap_or_default()
                    .split(' ')
                    .next()
                    .unwrap_or_default()
            ),
        ),
        // A person's operations, applied here in arrival order (the automatic ones are this
        // computer's own).
        "layout_ops" => core.layout_apply(
            text("project")?,
            req["ops"].as_array().map_or(&[][..], Vec::as_slice),
            false,
        ),
        "layout_since" => core.layout_since(
            text("project")?,
            req.get("have").and_then(Value::as_u64).unwrap_or(0),
        ),
        // Over the bridge the answer is one line: the text is capped to fit.
        "doc_get" => core.doc_get(
            text("doc")?,
            req.get("have").and_then(Value::as_str),
            DOC_TEXT_CAP,
        ),
        "memory_view" => crate::memory::request(req),
        // A page, a PDF page or a picture of this computer, drawn here for a viewer on another one.
        "doc_picture" => crate::app::picture::carry(core, req),
        // The reader on another computer browses this one's folders: names and kinds, and a text
        // file read by path (the checks of the local folder list).
        "folder_list" => core.folder_list(text("path")?),
        "doc_browse" => core.doc_browse(
            text("path")?,
            req["project"].as_str().unwrap_or_default(),
            req.get("have").and_then(Value::as_str),
            DOC_TEXT_CAP,
        ),
        // A project's notes and the lines that match: read at the computer that holds the project.
        "notes_view" => {
            let r = core.registry()?;
            crate::notes::view(&crate::notes::project(&r, req["project"].as_str())?)
        }
        "recall" => {
            let found = crate::notes::recall(
                &core.state,
                &crate::notes::Recall {
                    words: req["words"]
                        .as_array()
                        .map(|w| {
                            w.iter()
                                .filter_map(|x| x.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default(),
                    limit: req["limit"]
                        .as_u64()
                        .map_or(crate::notes::RECALL_LIMIT, |n| n.clamp(1, 50) as usize),
                    deep: req["deep"] == true,
                    project: req["project"].as_str().map(String::from),
                    bytes: crate::notes::RECALL_BYTES,
                },
            )?;
            Ok(crate::notes::recall_json(&found))
        }
        "doc_list" => Ok(if req["gallery"] == true {
            crate::web::mobile::gallery_local(core, req)?
        } else if req["details"] == true {
            crate::web::mobile::documents(core, req["all"] == true)
        } else {
            crate::web::docs::summaries(core)
        }),
        "doc_web" => crate::web::docs::bridge(core, req),
        "doc_page_files" => crate::web::docs::page_files(core, text("doc")?),
        "doc_url" => Ok(json!({"url": crate::web::docs::signed_url("", text("doc")?)?})),
        "screen" => screen(core, text("agent")?, text("run")?, req, asked),
        "pane_snapshot_v1" => {
            let run = text("run")?;
            let pane = pane_of(core, text("agent")?, run)?;
            pane_snapshot(core, &pane, run)
        }
        "watch" => watch.set(core, req, asked),
        // A suite ends a bridge by panic to check that its control clients end too.
        "test_panic" if crate::web::docs::testing() => panic!("bridge test panic"),
        "active" | "take_size" => {
            let app = text("app")?;
            if req["op"] == "take_size"
                || req["if_inactive"] != true
                || core.app_active().as_deref() != Some(app)
            {
                core.set_app_active(
                    app,
                    req["graphics"].as_bool(),
                    viewer_of(req)?,
                    req["op"] == "take_size",
                )?;
            }
            if req["op"] == "take_size" {
                asked.clear();
            }
            Ok(json!({}))
        }
        // Whatever went in, the pane's next screen is read at once.
        "keys" => send_keys(core, text("agent")?, text("run")?, req, watch, actor),
        "paste" => {
            let r = paste(core, text("agent")?, text("run")?, req, actor);
            watch.heat(text("run")?);
            r
        }
        "clip_put" => clip.put(core, text("agent")?, text("run")?, req),
        "file_upload" => file_upload(core, req),
        "web_session" => web_session(core, req, actor, false),
        "clip_set" => {
            let r = clip.set(core, text("agent")?, text("run")?, req);
            watch.heat(text("run")?);
            r
        }
        "act" => act_as(core, actor, req),
        other => bail!("unknown op {other}"),
    }
}

/// What the app's observer collects: every session, the projects, and whether a server owns this
/// state. The app calls this for its own computer and asks it of the others over the bridge. A
/// failing session read is `error`, with the projects and the server still listed.
pub fn list(core: &Core) -> Result<Value> {
    list_with(core, None)
}
/// The same; an app that already holds the retired documents says which (`done_have`, the
/// `docs_done_sig` of an earlier answer) and gets them again only when they changed.
pub fn list_with(core: &Core, done_have: Option<&str>) -> Result<Value> {
    list_from(core, done_have, None)
}
/// The same, with the sessions, their error and `connected` taken from an earlier answer instead
/// of read again: no tmux or `ps` process runs. For an app that knows nothing changed since.
pub fn list_reusing(core: &Core, earlier: &Value) -> Result<Value> {
    list_from(core, None, Some(earlier))
}
fn list_from(core: &Core, done_have: Option<&str>, earlier: Option<&Value>) -> Result<Value> {
    let registry = core.registry();
    let project_ordered = registry.as_ref().is_ok_and(|r| r.project_ordered);
    let projects: Vec<Value> = registry
        .map(|r| {
            r.projects
                .iter()
                .map(|p| {
                    let state = match r.project_main(&p.id) {
                        Err(_) => "ambiguous", Ok(Some(_)) if p.main_agent_id.is_some() => "explicit",
                        Ok(Some(_)) => "legacy", Ok(None) if p.main_agent_id.is_some() => "unavailable",
                        Ok(None) => "unset",
                    };
                    json!({"id":p.id,"name": p.name,"root":p.root,"gone":r.project_gone(p),"main_agent_id":p.main_agent_id,"main_state":state})
                })
                .collect()
        })
        .unwrap_or_default();
    let (error, sessions, connected) = match earlier {
        Some(e) => (
            e["error"].clone(),
            e["sessions"].clone(),
            e["connected"].clone(),
        ),
        None => {
            let sessions = core.session_list_quiet();
            (
                json!(sessions.as_ref().err().map(|e| format!("{e:#}"))),
                json!(sessions.unwrap_or_default()),
                json!(core.server().is_ok_and(|m| !m.is_empty())),
            )
        }
    };
    // The retired ones, for the gallery (a key an older app does not read), only when they changed
    // since the app's last answer: their count and newest time are the signature.
    let done: Vec<_> = core
        .doc_list_with(None, true)
        .into_iter()
        .filter(|d| d.done)
        .collect();
    let sig = format!(
        "{}:{}",
        done.len(),
        done.iter().map(|d| d.shown).max().unwrap_or(0)
    );
    let (docs_done, sent) = if done_have == Some(sig.as_str()) {
        (Value::Null, false)
    } else {
        (json!(done), true)
    };
    let mut answer = json!({
        "error": error,
        "sessions": sessions,
        "projects": projects,
        "project_ordered": project_ordered,
        "connected": connected,
        "docs": core.doc_list(None),
        "places": core.place_list(),
        "layouts": core.layout_seqs(),
        "layouts_by_id": core.layout_seqs_by_id(),
        "machine_id": core.machine_id().ok(),
        "foci": core.app_foci(),
        // This computer's load, for the person's computer row and for picking where work goes.
        "load": crate::machine::host_load(),
        "docs_done_sig": sig,
    });
    if sent {
        answer["docs_done"] = docs_done;
    }
    Ok(answer)
}

/// A fingerprint of the files a session list reads besides tmux: the registry and the tell queue
/// (every tell write renames a file into its folder, so the folder's time moves). When it is the
/// same, an earlier list's sessions still hold but for what only tmux shows, which the app follows
/// over control mode. The record of a person's typing is left out: it changes nothing the app
/// shows unless a tell is kept, and then every pass reads in full anyway (`time_matters`).
pub fn inputs_signature(core: &Core) -> u64 {
    use std::hash::{Hash, Hasher};
    use std::os::unix::fs::MetadataExt;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let tell = core.state.join("tell");
    let queues = std::fs::read_dir(tell.join("queue"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path());
    for path in [
        core.state.join("registry.json"),
        core.state.join("hook-status.json"),
        tell.join("mixed"),
    ]
    .into_iter()
    .chain(queues)
    {
        let m = std::fs::metadata(&path).ok();
        path.hash(&mut h);
        if path.file_name().is_some_and(|n| n == "hook-status.json") {
            // Hint publication is atomic but need not wait for disk or clock granularity.
            m.as_ref().map(|m| (m.dev(), m.ino())).hash(&mut h);
        }
        m.as_ref().map(|m| m.len()).hash(&mut h);
        m.and_then(|m| m.modified().ok()).hash(&mut h);
    }
    h.finish()
}

/// What a bridge last asked each pane's window for, and when.
pub(crate) type Asked = HashMap<String, ((u16, u16), Instant)>;
/// A pane that keeps another size than asked is asked again at most this often.
const REFIT_EVERY: Duration = Duration::from_secs(1);

/// For an app from before the active app was recorded (no `app` in its request): ask for its cell
/// size once per change, whoever else shows the pane.
pub(crate) fn fit_once(
    core: &Core,
    pane: &str,
    run: &str,
    size: (u16, u16),
    asked: &mut Asked,
) -> Result<()> {
    if size.0 < 2 || size.1 < 2 || asked.get(pane).is_some_and(|(s, _)| *s == size) {
        return Ok(());
    }
    verified(core, pane, run)?;
    asked.insert(pane.to_string(), (size, Instant::now()));
    resize(core, pane, size.0, size.1)
}

/// The window of `pane` is `now` and the cell `app` shows it in is `size`: ask for the cell's size
/// when that app is the one the person is using on this computer, and again whenever the window
/// drifts from it (another app resized it). Whether the window was resized.
pub(crate) fn refit(
    core: &Core,
    pane: &str,
    run: &str,
    size: (u16, u16),
    app: &str,
    now: (u16, u16),
    asked: &mut Asked,
) -> Result<bool> {
    if size.0 < 2 || size.1 < 2 || now == size {
        return Ok(false);
    }
    // A window that cannot take the size (or an app that is not the active one) is not tried in a loop.
    if asked
        .get(pane)
        .is_some_and(|(s, at)| *s == size && at.elapsed() < REFIT_EVERY)
    {
        return Ok(false);
    }
    asked.insert(pane.to_string(), (size, Instant::now()));
    // A web page can own sizing only after an explicit take; native activity takes it back.
    let active = core.app_active();
    if active.as_deref() != Some(app) && (active.is_some() || app.starts_with("web-")) {
        return Ok(false);
    }
    verified(core, pane, run)?;
    resize(core, pane, size.0, size.1)?;
    Ok(true)
}

fn screen(core: &Core, agent: &str, run: &str, req: &Value, asked: &mut Asked) -> Result<Value> {
    let (w, h) = (small(req, "width")?, small(req, "height")?);
    let scroll = usize::try_from(number(req, "scroll")?).context("scroll is too large")?;
    let pane = pane_of(core, agent, run)?;
    let app = req["app"].as_str();
    if app.is_none() {
        fit_once(core, &pane, run, (w, h), asked)?;
    }
    let read = || {
        read_screen(core, &pane, run, h, scroll)?.with_context(|| {
            format!("changed: pane {pane} no longer holds run {run}; touch nothing")
        })
    };
    let mut s = read()?;
    if let Some(app) = app
        && refit(core, &pane, run, (w, h), app, s.size, asked)?
    {
        s = read()?;
    }
    Ok(screen_json(&s))
}

/// A screen as the `screen` answer and the `screen` event carry it.
fn screen_json(s: &Screen) -> Value {
    json!({
        "rows": s.text, "history": s.history,
        "cursor": s.cursor.map(|(x, y)| json!([x, y])), "size": [s.size.0, s.size.1],
        "alt": s.alt, "mouse": s.mouse, "sgr": s.sgr,
    })
}

/// One bounded, read-only capture. Alternate screens expose only their current physical rows.
pub(crate) fn pane_snapshot(core: &Core, pane: &str, run: &str) -> Result<Value> {
    const RAW_CAP: usize = 6 << 20;
    verified(core, pane, run)?;
    let mut command = core.backend().tmux_cmd();
    command.args([
        "display-message",
        "-p",
        "-t",
        pane,
        CURSOR_FORMAT,
        ";",
        "capture-pane",
        "-p",
        "-e",
        "-N",
        "-S",
        "-",
        "-E",
        "-",
        "-t",
        pane,
        ";",
        "display-message",
        "-p",
        "-t",
        pane,
        CURSOR_FORMAT,
    ]);
    let bytes = clipboard::output_within(command, RAW_CAP, Duration::from_secs(3))
        .context("history snapshot unavailable or too large")?
        .context("history snapshot unavailable")?;
    let text = std::str::from_utf8(&bytes)?;
    let (before, rest) = text.split_once('\n').context("missing snapshot metadata")?;
    let (body, after) = rest
        .strip_suffix('\n')
        .unwrap_or(rest)
        .rsplit_once('\n')
        .context("missing snapshot rows")?;
    let first = screen_from("", before, run).context("changed: snapshot owner")?;
    let mut screen = screen_from(body, after, run).context("changed: snapshot owner")?;
    ensure!(
        first.size == screen.size && first.alt == screen.alt,
        "snapshot geometry or mode changed"
    );
    verified(core, pane, run)?;
    if screen.alt {
        let rows: Vec<_> = screen.text.split('\n').collect();
        screen.text = rows[rows.len().saturating_sub(usize::from(screen.size.1))..].join("\n");
        screen.history = 0;
    }
    let mut value = screen_json(&screen);
    value["pane"] = json!(pane);
    value["run"] = json!(run);
    value["complete"] = json!(!screen.alt);
    ensure!(
        serde_json::to_vec(&value)?.len() < (12 << 20) - 4096,
        "history snapshot response too large"
    );
    Ok(value)
}

/// The pane a run is on, from the registry. The run must exist and belong to the agent asked for.
fn pane_of(core: &Core, agent: &str, run: &str) -> Result<String> {
    let r = core.registry()?;
    let row = r
        .runs
        .iter()
        .find(|x| x.id == run)
        .with_context(|| format!("changed: no run {run}"))?;
    let owner = r
        .agents
        .iter()
        .find(|a| a.id == row.agent_id)
        .with_context(|| format!("changed: run {run} has no agent"))?;
    ensure!(
        owner.id == agent || owner.name == agent,
        "changed: run {run} belongs to {}, not {agent}",
        owner.name
    );
    Ok(row.pane.clone())
}

/// The pane still holds this run. Panes are cached from the last list; after a restart or a new
/// tmux server the same pane id can belong to another process, and nothing must be touched in it.
/// Used before a resize; typing, pasting and reading check inside the call that does them.
pub fn verified(core: &Core, pane: &str, run: &str) -> Result<()> {
    match core.tm(&["display-message", "-p", "-t", pane, "#{@pctl_run}"]) {
        Ok(found) if found.trim() == run => Ok(()),
        Ok(_) => bail!("changed: pane {pane} no longer holds run {run}; touch nothing"),
        Err(e) => bail!("changed: pane {pane} is gone ({e:#})"),
    }
}

/// Resize the pane's window to the viewer, then hand the size back to tmux when nobody is attached
/// to it. `resize-window` sets `window-size` to manual; with no client attached, unset it at once:
/// tmux 3.8 keeps the size and nothing is left behind however the viewer ends. With a client
/// attached, unsetting would hand the window straight back to that client's size, so it stays
/// manual until the viewer leaves. A control client (`crate::control`) is not a viewer.
pub fn resize(core: &Core, pane: &str, w: u16, h: u16) -> Result<()> {
    core.tm(&[
        "resize-window",
        "-t",
        pane,
        "-x",
        &w.to_string(),
        "-y",
        &h.to_string(),
    ])?;
    if core
        .tm(&["list-clients", "-t", pane, "-f", NOT_CONTROL, "-F", "x"])?
        .is_empty()
    {
        core.tm(&["set-option", "-wu", "-t", pane, "window-size"])?;
    }
    Ok(())
}

/// A `list-clients` filter that leaves out control clients.
pub(crate) use crate::backend::NOT_CONTROL;

/// A pane's screen as the viewer needs it: the raw text, the cursor when it is visible, the pane
/// size and the history size, and whether the program there is full-screen (`alt`) and reads the
/// mouse (`mouse`, `sgr` for the SGR encoding): then the wheel belongs to it, not to tmux history.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Screen {
    pub text: String,
    pub cursor: Option<(u16, u16)>,
    pub size: (u16, u16),
    pub history: usize,
    pub alt: bool,
    pub mouse: bool,
    pub sgr: bool,
}

impl Screen {
    /// A screen from a `screen` answer.
    pub fn from_answer(v: &Value) -> Screen {
        let pair = |k: &str| {
            let a = v.get(k).and_then(Value::as_array);
            let n = |i: usize| a.and_then(|a| a.get(i)).and_then(Value::as_u64);
            Some((n(0)? as u16, n(1)? as u16))
        };
        Screen {
            text: v["rows"].as_str().unwrap_or_default().to_string(),
            cursor: pair("cursor"),
            size: pair("size").unwrap_or_default(),
            history: v["history"].as_u64().unwrap_or(0) as usize,
            alt: v["alt"].as_bool().unwrap_or(false),
            mouse: v["mouse"].as_bool().unwrap_or(false),
            sgr: v["sgr"].as_bool().unwrap_or(false),
        }
    }
}

/// Read the pane's screen, `h` rows ending `scroll` lines above the bottom. The same call reads
/// the pane's run: None when it is not `run` (or the pane is gone), and what was read is dropped.
pub fn read_screen(
    core: &Core,
    pane: &str,
    run: &str,
    h: u16,
    scroll: usize,
) -> Result<Option<Screen>> {
    let pane_h = if scroll > 0 {
        core.tm(&["display-message", "-p", "-t", pane, "#{pane_height}"])
            .ok()
            .and_then(|t| t.trim().parse::<i64>().ok())
            .unwrap_or(0)
    } else {
        0
    };
    let (start, end) = scroll_range(pane_h, h, scroll);
    let (start, end) = (start.to_string(), end.to_string());
    // -N keeps trailing blanks: a coloured bar (a message box, a selected row) reaches the edge.
    let mut args = vec!["capture-pane", "-p", "-e", "-N", "-t", pane];
    if scroll > 0 {
        args.extend(["-S", &start, "-E", &end]);
    }
    args.extend([";", "display-message", "-p", "-t", pane, CURSOR_FORMAT]);
    let out = match core.tm(&args) {
        Ok(out) => out,
        Err(e) if e.to_string().contains("can't find") => return Ok(None),
        Err(e) => return Err(e),
    };
    let (body, last) = out.rsplit_once('\n').unwrap_or(("", out.as_str()));
    Ok(screen_from(body, last, run))
}

/// The rows `capture-pane -S/-E` takes for a view `h` rows high, `scroll` lines above the live one,
/// of a pane `pane_h` rows high. A pane taller than the view shows its bottom rows live; scrolled
/// back it keeps that anchor, so the window is `scroll` lines above the live one, not above the
/// pane's top.
pub(crate) fn scroll_range(pane_h: i64, h: u16, scroll: usize) -> (i64, i64) {
    let anchor = pane_h.saturating_sub(i64::from(h)).max(0);
    let back = i64::try_from(scroll).unwrap_or(i64::MAX);
    (
        anchor.saturating_sub(back),
        anchor
            .saturating_add(i64::from(h))
            .saturating_sub(1)
            .saturating_sub(back),
    )
}

/// A screen from the rows and the `CURSOR_FORMAT` line read after them; None when the pane holds
/// another run.
pub(crate) fn screen_from(body: &str, last: &str, run: &str) -> Option<Screen> {
    let mut fields = last.splitn(10, ' ');
    let m: Vec<u64> = fields
        .by_ref()
        .take(9)
        .filter_map(|v| v.parse().ok())
        .collect();
    if fields.next() != Some(run) {
        return None;
    }
    let mut screen = Screen {
        text: body.to_string(),
        ..Screen::default()
    };
    if m.len() == 9 {
        screen.cursor = (m[2] == 1).then_some((m[0] as u16, m[1] as u16));
        screen.size = (m[3] as u16, m[4] as u16);
        screen.history = m[5] as usize;
        (screen.alt, screen.mouse, screen.sgr) = (m[6] == 1, m[7] == 1, m[8] == 1);
    }
    Some(screen)
}

/// Starts the line `read_screens` reads each pane's fields from: a control character no pane text
/// holds.
const END: char = '\u{1e}';

/// Several panes' live screens (not scrolled back) in one tmux call, each checked for its run as in
/// `read_screen`: `(pane, run, height)` in, one answer each out. If tmux fails for the whole call
/// (one pane is gone: tmux stops at the first error) every pane is read on its own.
pub fn read_screens(core: &Core, cells: &[(&str, &str, u16)]) -> Vec<Result<Option<Screen>>> {
    let format = format!("{END}{CURSOR_FORMAT}");
    let mut args: Vec<&str> = vec![];
    for (i, (pane, ..)) in cells.iter().enumerate() {
        if i > 0 {
            args.push(";");
        }
        args.extend(["capture-pane", "-p", "-e", "-N", "-t", pane]);
        args.extend([";", "display-message", "-p", "-t", pane, &format]);
    }
    if let Ok(out) = core.tm(&args) {
        let mut found = vec![];
        let mut rows: Vec<&str> = vec![];
        for line in out.split('\n') {
            match line.strip_prefix(END) {
                Some(fields) => {
                    let run = cells.get(found.len()).map_or("", |c| c.1);
                    found.push(screen_from(&rows.join("\n"), fields, run));
                    rows.clear();
                }
                None => rows.push(line),
            }
        }
        if found.len() == cells.len() {
            return found.into_iter().map(Ok).collect();
        }
    }
    cells
        .iter()
        .map(|(pane, run, h)| read_screen(core, pane, run, *h, 0))
        .collect()
}

/// `s` as one tmux command argument, for a command inside another command.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// What `while_run` prints when the run changed.
const RUN_CHANGED: &str = "pctl-run-changed";
const INPUT_HELD: &str = "pctl-input-held";
pub(crate) const INPUT_OFF: &str = "busy: pane input is off; no input sent";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputWrite {
    Sent,
    RunChanged,
    Held,
}
impl InputWrite {
    pub(crate) fn sent(self) -> Result<bool> {
        match self {
            Self::Sent => Ok(true),
            Self::RunChanged => Ok(false),
            Self::Held => bail!(INPUT_OFF),
        }
    }
}
fn write_command(pane: &str, run: &str, then: &str, otherwise: &str) -> Vec<String> {
    let run_gate = format!("#{{==:#{{@pctl_run}},{run}}}");
    let refusal = format!(
        "if-shell -F -t {} {} {} {}",
        quote(pane),
        quote(&run_gate),
        quote(&format!("display-message -p {INPUT_HELD}{otherwise}")),
        quote(&format!("display-message -p {RUN_CHANGED}{otherwise}")),
    );
    vec![
        "if-shell".into(),
        "-F".into(),
        "-t".into(),
        pane.into(),
        format!("#{{&&:{run_gate},#{{==:#{{pane_input_off}},0}}}}"),
        then.into(),
        refusal,
    ]
}
fn write_result(out: &str) -> InputWrite {
    if out.contains(RUN_CHANGED) {
        InputWrite::RunChanged
    } else if out.contains(INPUT_HELD) {
        InputWrite::Held
    } else {
        InputWrite::Sent
    }
}

/// Run `then` only for the same run with input enabled, in one native command.
/// Both refusal branches run `otherwise`, including owned paste-buffer cleanup.
/// `otherwise` is a command with its own leading " ; ", or empty.
fn while_run(
    core: &Core,
    pane: &str,
    run: &str,
    then: &str,
    otherwise: &str,
) -> Result<InputWrite> {
    // The run goes into a format; an id with a format character is not one of ours.
    if !run
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    {
        return Ok(InputWrite::RunChanged);
    }
    let command = write_command(pane, run, then, otherwise);
    let out = core.tm(&command.iter().map(String::as_str).collect::<Vec<_>>())?;
    Ok(write_result(&out))
}

/// `while_run`, over a control connection when the pane has one (no process start): the same
/// tmux command, so the check and the act are still one call.
fn while_run_via(
    core: &Core,
    control: Option<Arc<control::Control>>,
    pane: &str,
    run: &str,
    then: &str,
    otherwise: &str,
) -> Result<InputWrite> {
    if !run
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    {
        return Ok(InputWrite::RunChanged);
    }
    let line = write_command(pane, run, then, otherwise)
        .iter()
        .map(|s| quote(s))
        .collect::<Vec<_>>()
        .join(" ");
    match control.and_then(|c| c.command(pane, &line)) {
        Some(out) => Ok(write_result(&out?)),
        None => while_run(core, pane, run, then, otherwise),
    }
}

/// Type the keys (text to send with `-l`, or key names) into the pane, in one tmux call that also
/// checks the run, over the pane's control connection when it has one. Recording must succeed
/// before typing; the operation and registry locks keep a handover out of that interval.
pub fn type_keys(
    core: &Core,
    control: Option<Arc<control::Control>>,
    pane: &str,
    run: &str,
    keys: &[(bool, String)],
    typing: bool,
) -> Result<InputWrite> {
    admit_input(core, pane, run, typing, || {
        while_run_via(core, control, pane, run, &send_command(pane, keys), "")
    })
}

fn admit_input(
    core: &Core,
    pane: &str,
    run: &str,
    typing: bool,
    send: impl FnOnce() -> Result<InputWrite>,
) -> Result<InputWrite> {
    let snapshot = core.registry()?;
    let Some(record) = snapshot.runs.iter().find(|r| r.pane == pane && r.id == run) else {
        return Ok(InputWrite::RunChanged);
    };
    let _op = core.op_try(&record.agent_id)?;
    let _lock = core.lock()?;
    let r = core.registry()?;
    let Some(record) = r.runs.iter().find(|r| r.pane == pane && r.id == run) else {
        return Ok(InputWrite::RunChanged);
    };
    core.guard(&r, &record.agent_id, run, true)
        .context("changed: pane identity no longer matches the shown run")?;
    core.refresh_event_locked(
        &r,
        &record.agent_id,
        run,
        if typing { "person_input" } else { "input" },
    )?;
    let result = send()?;
    if result == InputWrite::Held {
        core.audit("input_refused", run, INPUT_OFF)
            .with_context(|| format!("{INPUT_OFF}; refusal audit failed"))?;
    }
    Ok(result)
}
fn pointer_keys(keys: &[(bool, String)]) -> bool {
    !keys.is_empty()
        && keys.iter().all(|(literal, key)| {
            if !literal {
                return matches!(
                    key.as_str(),
                    "Up" | "Down"
                        | "Left"
                        | "Right"
                        | "PageUp"
                        | "PageDown"
                        | "PPage"
                        | "NPage"
                        | "Home"
                        | "End"
                );
            }
            let mut rest = key.as_str();
            while let Some(after) = rest.strip_prefix("\x1b[<") {
                let Some(end) = after.find(['M', 'm']) else {
                    return false;
                };
                let fields: Vec<_> = after[..end].split(';').collect();
                if fields.len() != 3
                    || fields.iter().any(|f| {
                        f.is_empty()
                            || !f.bytes().all(|b| b.is_ascii_digit())
                            || f.parse::<u32>().is_err()
                    })
                {
                    return false;
                }
                rest = &after[end + 1..];
            }
            rest.is_empty() && !key.is_empty()
        })
}

/// The tmux commands that type `keys` into the pane.
fn send_command(pane: &str, keys: &[(bool, String)]) -> String {
    keys.iter()
        .map(|(lit, key)| {
            format!(
                "send-keys -t {pane} {}-- {}",
                if *lit { "-l " } else { "" },
                quote(key)
            )
        })
        .collect::<Vec<_>>()
        .join(" ; ")
}

fn send_keys(
    core: &Core,
    agent: &str,
    run: &str,
    req: &Value,
    watch: &watch::Watch,
    actor: &Actor,
) -> Result<Value> {
    let asked = req
        .get("keys")
        .and_then(Value::as_array)
        .context("missing keys")?;
    let keys: Vec<(bool, String)> = asked
        .iter()
        .map(|k| {
            let lit = k
                .get("literal")
                .and_then(Value::as_bool)
                .context("key needs literal")?;
            let key = k
                .get("key")
                .and_then(Value::as_str)
                .context("key needs key")?;
            Ok((lit, key.to_string()))
        })
        .collect::<Result<_>>()?;
    let pane = pane_of(core, agent, run)?;
    let pointer = req["typing"] == false && pointer_keys(&keys);
    let typed = do_action(
        core,
        actor,
        Action::Keys {
            target: agent.to_string(),
            run: Some(run.to_string()),
            keys,
            via: Some(Via {
                pane: pane.clone(),
                control: watch.control(),
                typing: !pointer,
            }),
            shell: false,
            seen: None,
        },
    );
    watch.heat(run);
    ensure!(
        typed.kind != Kind::Noop,
        "changed: pane {pane} no longer holds run {run}; touch nothing"
    );
    typed.into_result()?;
    Ok(json!({}))
}

/// Paste `text` into the pane as one bracketed paste, checking the run in the call that pastes.
/// A held or changed-run refusal removes the owned paste buffer without sending it.
pub fn paste_text(core: &Core, pane: &str, run: &str, text: &str) -> Result<InputWrite> {
    admit_input(core, pane, run, true, || {
        let buffer = format!("pctl-app-{}", std::process::id());
        core.tm_input(&["load-buffer", "-b", &buffer, "-"], text.as_bytes())?;
        while_run(
            core,
            pane,
            run,
            &format!("paste-buffer -p -d -b {buffer} -t {pane}"),
            &format!(" ; delete-buffer -b {buffer}"),
        )
    })
}

fn paste(core: &Core, agent: &str, run: &str, req: &Value, actor: &Actor) -> Result<Value> {
    let text = req
        .get("text")
        .and_then(Value::as_str)
        .context("missing text")?;
    let pane = pane_of(core, agent, run)?;
    let pasted = do_action(
        core,
        actor,
        Action::Paste {
            target: agent.to_string(),
            run: Some(run.to_string()),
            text: text.to_string(),
            via: Some(Via {
                pane: pane.clone(),
                control: None,
                typing: true,
            }),
        },
    );
    ensure!(
        pasted.kind != Kind::Noop,
        "changed: pane {pane} no longer holds run {run}; touch nothing"
    );
    pasted.into_result()?;
    Ok(json!({}))
}

/// The largest piece of an image one `clip_put` carries, before base64.
pub const CLIP_PIECE: usize = 512 << 10;

pub(crate) const MAX_UPLOAD: usize = 20 << 20;
const MAX_STAGED: usize = 10;
const STAGED_AGE: u64 = 24 * 60 * 60;

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct UploadStage {
    run: String,
    files: Vec<StagedFile>,
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct StagedFile {
    id: String,
    in_flight: bool,
}
fn upload_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && id.as_bytes()[0].is_ascii_digit()
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
}
fn upload_lock(dir: &Path) -> Result<File> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(".lock"))?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.permissions().mode() & 0o077 == 0,
        "attachment lock must be a private regular file"
    );
    Ok(file)
}
fn remove_upload(dir: &Path, id: &str) -> Result<()> {
    ensure!(upload_id(id), "invalid attachment id");
    for path in [dir.join(id), dir.join(format!(".{id}.part"))] {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
fn expired_upload(meta: &fs::Metadata, now: u64) -> Result<bool> {
    Ok(meta
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .is_ok_and(|t| now.saturating_sub(t.as_secs()) >= STAGED_AGE))
}
impl UploadStage {
    fn load(dir: &Path) -> Result<Self> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join(".pending.json"))
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        let meta = file.metadata()?;
        ensure!(
            meta.is_file()
                && meta.nlink() == 1
                && meta.len() <= 16 * 1024
                && meta.permissions().mode() & 0o077 == 0,
            "invalid attachment staging metadata"
        );
        let stage: Self = serde_json::from_reader(file.take(16 * 1024 + 1))?;
        ensure!(
            stage.run.len() <= 256
                && stage.files.len() <= MAX_STAGED
                && stage.files.iter().all(|f| upload_id(&f.id)),
            "invalid attachment staging metadata"
        );
        Ok(stage)
    }
    fn save(&self, dir: &Path) -> Result<()> {
        crate::atomic_json(&dir.join(".pending.json"), self)
    }
    fn reap(&mut self, dir: &Path) -> Result<()> {
        let now = crate::now();
        let mut kept = Vec::new();
        for entry in &self.files {
            let final_path = dir.join(&entry.id);
            let path = if final_path.exists() {
                final_path
            } else {
                dir.join(format!(".{}.part", entry.id))
            };
            match fs::symlink_metadata(&path) {
                Ok(meta) if expired_upload(&meta, now)? => {
                    // A killed sender may already have delivered the prompt: preserve its inputs.
                    if !entry.in_flight {
                        remove_upload(dir, &entry.id)?;
                    }
                }
                Ok(_) => kept.push(entry.clone()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        if kept.len() != self.files.len() {
            self.files = kept;
            self.save(dir)?;
        }
        // Old bridges could leave a part without metadata; finalized legacy inputs stay intact.
        for path in fs::read_dir(dir)?.filter_map(|entry| entry.ok().map(|e| e.path())) {
            let name = path.file_name().and_then(|v| v.to_str()).unwrap_or("");
            if let Some(id) = name.strip_prefix('.').and_then(|s| s.strip_suffix(".part"))
                && upload_id(id)
                && !self.files.iter().any(|f| f.id == id)
            {
                let meta = fs::symlink_metadata(&path)?;
                if meta.is_file() && expired_upload(&meta, now)? {
                    fs::remove_file(path)?;
                }
            }
        }
        Ok(())
    }
}

/// Reap unsent copies while a web listener runs, and on the next upload on a remote owner.
pub(crate) fn cleanup_uploads(core: &Core) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let root = core.state.join("uploads");
    if !root.exists() {
        return Ok(());
    }
    let meta = fs::symlink_metadata(&root)?;
    ensure!(
        meta.is_dir() && meta.permissions().mode() & 0o077 == 0,
        "invalid attachment folder"
    );
    for entry in fs::read_dir(root)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                eprintln!("attachment cleanup skipped an entry: {error}");
                continue;
            }
        };
        if uuid::Uuid::parse_str(&entry.file_name().to_string_lossy()).is_err() {
            continue;
        }
        let dir = entry.path();
        let result = (|| -> Result<()> {
            let meta = fs::symlink_metadata(&dir)?;
            ensure!(
                meta.is_dir() && meta.permissions().mode() & 0o077 == 0,
                "invalid attachment folder"
            );
            let lock = upload_lock(&dir)?;
            match fs2::FileExt::try_lock_exclusive(&lock) {
                Ok(()) => UploadStage::load(&dir)?.reap(&dir)?,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
            Ok(())
        })();
        if let Err(error) = result {
            eprintln!("attachment cleanup skipped {}: {error:#}", dir.display());
        }
    }
    Ok(())
}

/// Reserve the prompt's inputs before delivery; only definitely-unsent inputs may expire.
pub(crate) fn with_uploads(
    core: &Core,
    name: &str,
    request: &Value,
    send: impl FnOnce(Option<&str>) -> Result<Value>,
) -> Result<Value> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let ids = request
        .get("uploads")
        .map(|v| v.as_array().context("uploads must be an array"))
        .transpose()?;
    ensure!(
        ids.is_none_or(|v| v.len() <= MAX_STAGED),
        "Attach at most 10 files per message"
    );
    let r = core.registry()?;
    let agent = core.by_name(&r, name)?;
    let dir = core.state.join("uploads").join(&agent.id);
    if !dir.exists() {
        ensure!(
            ids.is_none_or(Vec::is_empty),
            "attachment expired; remove and attach it again"
        );
        return send(None);
    }
    for folder in [core.state.join("uploads"), dir.clone()] {
        let meta = fs::symlink_metadata(folder)?;
        ensure!(
            meta.is_dir() && meta.permissions().mode() & 0o077 == 0,
            "invalid attachment folder"
        );
    }
    let lock = upload_lock(&dir)?;
    fs2::FileExt::lock_exclusive(&lock)?;
    let mut stage = UploadStage::load(&dir)?;
    stage.reap(&dir)?;
    // Older open pages only send paths; conservatively retain the known files they mention.
    let selected: Vec<String> = match ids {
        Some(ids) => ids
            .iter()
            .map(|id| {
                id.as_str()
                    .filter(|id| upload_id(id))
                    .map(str::to_owned)
                    .context("invalid attachment id")
            })
            .collect::<Result<_>>()?,
        None => stage
            .files
            .iter()
            .filter(|f| {
                request["text"]
                    .as_str()
                    .unwrap_or("")
                    .contains(dir.join(&f.id).to_string_lossy().as_ref())
            })
            .map(|f| f.id.clone())
            .collect(),
    };
    if selected.is_empty() {
        drop(lock);
        return send(None);
    }
    let run = r
        .runs
        .iter()
        .find(|run| run.agent_id == agent.id)
        .context("session is not running")?;
    ensure!(
        stage.run == run.id
            && request
                .get("run")
                .is_none_or(|v| v.as_str() == Some(run.id.as_str())),
        "changed: attachment target run changed; remove and attach the files again"
    );
    let unique: std::collections::HashSet<_> = selected.iter().map(String::as_str).collect();
    ensure!(unique.len() == selected.len(), "duplicate attachment id");
    for id in &selected {
        ensure!(
            stage.files.iter().any(|f| f.id == *id && !f.in_flight),
            "attachment expired or is already being submitted; check the session"
        );
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join(id))?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.nlink() == 1 && meta.permissions().mode() & 0o077 == 0,
            "attachment must be a private regular file"
        );
    }
    for file in &mut stage.files {
        if unique.contains(file.id.as_str()) {
            file.in_flight = true;
        }
    }
    stage.save(&dir)?;
    drop(lock);
    let result = send(Some(&run.id));
    let committed = match &result {
        Ok(_) => true,
        Err(e) => crate::error_code(&format!("{e:#}")) == "outcome_unknown",
    };
    let finish = (|| -> Result<()> {
        let lock = upload_lock(&dir)?;
        fs2::FileExt::lock_exclusive(&lock)?;
        let mut stage = UploadStage::load(&dir)?;
        if committed {
            stage.files.retain(|f| !unique.contains(f.id.as_str()));
        } else {
            for f in &mut stage.files {
                if unique.contains(f.id.as_str()) {
                    f.in_flight = false;
                }
            }
        }
        stage.save(&dir)
    })();
    finish.context("outcome_unknown: Attachment bookkeeping failed after submission. Do not resend; check the session.")?;
    result
}

/// Private files beside the clipboard transfer; these operations never touch a clipboard or pane.
pub(crate) fn file_upload(core: &Core, req: &Value) -> Result<Value> {
    if matches!(req["action"].as_str(), Some("inspect" | "read")) {
        return crate::conversation::attachments::read(core, req);
    }
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let text = |key: &str| req[key].as_str().with_context(|| format!("missing {key}"));
    let _expected = crate::session::Expecting::enter(core, text("agent")?, req.get("expected"))?;
    let registry = core.registry()?;
    let agent = core.by_name(&registry, text("agent")?)?;
    let action = text("action")?;
    if action == "begin" {
        cleanup_uploads(core)?;
    }
    if action != "remove" {
        ensure!(
            registry
                .runs
                .iter()
                .any(|r| r.agent_id == agent.id && r.id == req["run"]),
            "changed: attachment target run changed"
        );
    }
    let dir = core.state.join("uploads").join(&agent.id);
    for folder in [core.state.join("uploads"), dir.clone()] {
        match fs::DirBuilder::new().mode(0o700).create(&folder) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        let meta = fs::symlink_metadata(&folder)?;
        ensure!(
            meta.is_dir() && meta.permissions().mode() & 0o077 == 0,
            "attachment folder must be a private directory"
        );
    }
    let lock = upload_lock(&dir)?;
    fs2::FileExt::lock_exclusive(&lock)?;
    let mut stage = UploadStage::load(&dir)?;
    stage.reap(&dir)?;
    if action == "begin" {
        if stage.run != text("run")? {
            for old in &stage.files {
                if !old.in_flight {
                    remove_upload(&dir, &old.id)?;
                }
            }
            stage.files.clear();
            stage.run = text("run")?.into();
        }
        ensure!(
            stage.files.len() < MAX_STAGED,
            "Attach at most 10 files per message; send or remove the staged files first"
        );
        ensure!(
            number(req, "bytes")? <= MAX_UPLOAD as u64,
            "Files must be 20 MiB or smaller"
        );
        let name = text("filename")?;
        ensure!(name.len() <= 1024, "file name too long");
        let name: String = name
            .chars()
            .take(120)
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let name = if name.is_empty() { "attachment" } else { &name };
        let id = format!("{}-{}-{name}", crate::now(), uuid::Uuid::new_v4().simple());
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(format!(".{id}.part")))?;
        stage.files.push(StagedFile {
            id: id.clone(),
            in_flight: false,
        });
        if let Err(error) = stage.save(&dir) {
            let _ = remove_upload(&dir, &id);
            return Err(error);
        }
        return Ok(json!({"upload":id}));
    }
    let id = text("upload")?;
    ensure!(upload_id(id), "invalid attachment id");
    let part = dir.join(format!(".{id}.part"));
    let file = dir.join(id);
    if action == "remove" {
        if !stage.files.iter().any(|f| f.id == id && !f.in_flight) {
            return Ok(json!({"removed":true,"retained":file.exists() || part.exists()}));
        }
        remove_upload(&dir, id)?;
        stage.files.retain(|f| f.id != id);
        stage.save(&dir)?;
        return Ok(json!({"removed":true}));
    }
    ensure!(
        stage.run == text("run")? && stage.files.iter().any(|f| f.id == id && !f.in_flight),
        "attachment expired or is already being submitted"
    );
    let mut out = OpenOptions::new()
        .read(true)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&part)?;
    fs2::FileExt::lock_exclusive(&out)?;
    let meta = out.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.permissions().mode() & 0o077 == 0,
        "attachment must be a private regular file"
    );
    match action {
        "put" => {
            let data = text("data")?;
            ensure!(
                data.len() <= CLIP_PIECE.div_ceil(3) * 4,
                "attachment piece too large"
            );
            let data = unbase64(data).context("attachment data is not base64")?;
            ensure!(
                data.len() <= CLIP_PIECE && meta.len() + data.len() as u64 <= MAX_UPLOAD as u64,
                "Files must be 20 MiB or smaller"
            );
            ensure!(
                number(req, "offset")? == meta.len(),
                "attachment piece is out of order"
            );
            out.write_all(&data)?;
            Ok(json!({"bytes":meta.len() + data.len() as u64}))
        }
        "finish" => {
            ensure!(
                number(req, "bytes")? == meta.len() && meta.len() <= MAX_UPLOAD as u64,
                "attachment size does not match"
            );
            out.sync_all()?;
            // A second finish cannot replace an existing file, even if a request is retried.
            fs::hard_link(&part, &file)?;
            fs::remove_file(&part)?;
            Ok(json!({"upload":id,"path":file.canonicalize()?,"bytes":meta.len()}))
        }
        _ => bail!("unknown attachment action"),
    }
}

/// An image on its way to this computer's clipboard: `clip_put` pieces are appended to a private
/// file, `clip_set` checks it and puts it on the clipboard. One folder per bridge process, made on
/// the first piece and removed with the bridge.
pub(crate) struct Clip {
    dir: PathBuf,
    /// The pieces and bytes received so far; 0 when no image is under way.
    pieces: u64,
    size: usize,
}

impl Clip {
    pub(crate) fn new(core: &Core) -> Self {
        Self {
            dir: core.state.join(format!("clip-{}", std::process::id())),
            pieces: 0,
            size: 0,
        }
    }

    fn file(&self) -> PathBuf {
        self.dir.join("image.png")
    }

    /// Forget the image and delete its file.
    fn drop_image(&mut self) {
        (self.pieces, self.size) = (0, 0);
        let _ = fs::remove_file(self.file());
    }

    /// The pane is the agent's and still holds the run, so the clipboard is not touched for another.
    fn check(core: &Core, agent: &str, run: &str) -> Result<()> {
        let pane = pane_of(core, agent, run)?;
        verified(core, &pane, run)?;
        ensure!(
            core.refresh_pane_input(&pane, run)?,
            "changed: image target run changed"
        );
        Ok(())
    }

    fn put(&mut self, core: &Core, agent: &str, run: &str, req: &Value) -> Result<Value> {
        Self::check(core, agent, run)?;
        let seq = number(req, "seq")?;
        // Piece 0 starts an image over; the others must follow on.
        ensure!(
            seq == 0 || seq == self.pieces,
            "clip_put: piece {seq} came after {} pieces",
            self.pieces
        );
        let data = unbase64(
            req.get("data")
                .and_then(Value::as_str)
                .context("missing data")?,
        )
        .context("clip_put: data is not base64")?;
        ensure!(
            data.len() <= CLIP_PIECE,
            "clip_put: a piece is at most {} KB",
            CLIP_PIECE >> 10
        );
        let size = if seq == 0 { 0 } else { self.size } + data.len();
        ensure!(
            size <= MAX_IMAGE,
            "clip_put: the image is over {} MB",
            MAX_IMAGE >> 20
        );
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        let mut file = OpenOptions::new();
        file.create(true).mode(0o600);
        if seq == 0 {
            file.write(true).truncate(true);
        } else {
            file.append(true);
        }
        file.open(self.file())?.write_all(&data)?;
        (self.pieces, self.size) = (seq + 1, size);
        Ok(json!({}))
    }

    fn set(&mut self, core: &Core, agent: &str, run: &str, req: &Value) -> Result<Value> {
        let r = self.set_image(core, agent, run, req);
        self.drop_image();
        r.map(|()| json!({}))
    }

    fn set_image(&self, core: &Core, agent: &str, run: &str, req: &Value) -> Result<()> {
        Self::check(core, agent, run)?;
        ensure!(
            req.get("kind").and_then(Value::as_str) == Some("png"),
            "clip_set: only png"
        );
        let bytes = number(req, "bytes")?;
        ensure!(
            self.pieces > 0 && bytes <= MAX_IMAGE as u64 && bytes == self.size as u64,
            "clip_set: {} bytes arrived, {bytes} expected",
            self.size
        );
        let mut head = [0; 8];
        fs::File::open(self.file())?.read_exact(&mut head)?;
        ensure!(clipboard::is_png(&head), "clip_set: not a png");
        clipboard::write_image(&self.file())
    }
}

impl Drop for Clip {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// bash, as Ghostty starts it here: `$SHELL` when that is bash, else a Homebrew or system bash.
pub fn bash() -> String {
    let shell = std::env::var("SHELL").unwrap_or_default();
    if std::path::Path::new(&shell)
        .file_name()
        .is_some_and(|n| n == "bash")
    {
        return shell;
    }
    ["/opt/homebrew/bin/bash", "/usr/local/bin/bash", "/bin/bash"]
        .into_iter()
        .find(|p| std::path::Path::new(p).is_file())
        .unwrap_or("bash")
        .to_string()
}

/// Which of this process's viewer records `req` is about: its own (none named), or one of a web
/// page's (`w<n>`, named by the web listener, never by the page).
fn viewer_of(req: &Value) -> Result<&str> {
    let viewer = req["viewer"].as_str().unwrap_or_default();
    ensure!(
        viewer.len() <= 16 && viewer.bytes().all(|b| b.is_ascii_alphanumeric()),
        "invalid viewer"
    );
    Ok(viewer)
}

/// The person at the app that sent `req`: the app names itself with `device`; one that does not
/// (an older app) is just "app".
fn person_of(req: &Value) -> Actor {
    Actor::Person {
        device: req["device"].as_str().unwrap_or("app").to_string(),
    }
}

/// One action on an agent or project: the calls the app makes for its own computer, the same
/// ones for another computer's app over the bridge. `action` is restart, stop (with the `run` that
/// was shown), start (`new` for a new conversation), remove, close (remove, with the closed log),
/// end (stop the run, then close),
/// or new_tab (a bash tab named `name` in `project`, in `folder` when given).
pub fn act(core: &Core, req: &Value) -> Result<Value> {
    act_as(core, &person_of(req), req)
}

pub(crate) fn act_as(core: &Core, actor: &Actor, req: &Value) -> Result<Value> {
    let text = |name: &str| -> Result<&str> {
        req.get(name)
            .and_then(Value::as_str)
            .with_context(|| format!("missing {name}"))
    };
    let optional = |name: &str| {
        req.get(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
    };
    match text("action")? {
        "project_order" => {
            let legacy: Vec<String> = req
                .get("legacy")
                .map(|v| serde_json::from_value(v.clone()))
                .transpose()?
                .unwrap_or_default();
            let project = req
                .get("project_id")
                .map(|v| v.as_str().context("invalid project_id"))
                .transpose()?
                .map(String::from);
            let up = req
                .get("up")
                .map(|v| v.as_bool().context("invalid up"))
                .transpose()?
                .unwrap_or(false);
            return do_action(
                core,
                actor,
                Action::ProjectOrder {
                    project,
                    up,
                    legacy,
                },
            )
            .into_result();
        }
        "project_main_get" => {
            return core.project_main_view(text("project")?);
        }
        "project_main" => {
            let action = Action::SetMain {
                project: text("project_id")?.into(),
                session: text("agent_id")?.into(),
            };
            return do_action(core, actor, action).into_result();
        }
        "project_add" => {
            let action = Action::ProjectAdd {
                name: text("name")?.into(),
                root: text("folder")?.into(),
            };
            // `id` names the request in an answer: the project's id goes as `project_id`.
            return do_action(core, actor, action)
                .into_result()
                .map(|p| json!({"project_id": p["id"], "name": p["name"], "root": p["root"]}));
        }
        "project_rename" | "project_remove" | "session_rename" => {
            let action = match text("action")? {
                "project_rename" => Action::ProjectRename {
                    project: text("project")?.into(),
                    name: text("name")?.into(),
                },
                "project_remove" => Action::ProjectRemove {
                    project: text("project")?.into(),
                    sessions: req.get("sessions").and_then(Value::as_array).map(|s| {
                        s.iter()
                            .filter_map(|n| Some(n.as_str()?.to_string()))
                            .collect()
                    }),
                },
                _ => Action::SessionRename {
                    target: text("agent")?.into(),
                    name: text("name")?.into(),
                },
            };
            let outcome = do_action(core, actor, action);
            let say = outcome.say.clone();
            outcome.into_result()?;
            return Ok(json!({"say": say}));
        }
        "project_info" => {
            let r = core.registry()?;
            let name = text("project")?;
            let matches: Vec<_> = r.projects.iter().filter(|p| p.name == name).collect();
            ensure!(
                matches.len() == 1,
                "project name missing or ambiguous; use project ID with the CLI"
            );
            let p = matches[0];
            let status = match std::fs::metadata(&p.root) {
                Ok(m) if m.is_dir() => "Folder available".to_string(),
                Ok(_) => "Reconnect needed: root is not a directory".into(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    "Reconnect needed: folder missing".into()
                }
                Err(e) => format!("Path unverified: {e}"),
            };
            return Ok(json!({"root":p.root, "path_status":status}));
        }
        "project_root" => {
            ensure!(
                std::path::Path::new(text("folder")?).is_absolute(),
                "root must be an absolute path on the project's host"
            );
            let r = core.registry()?;
            let name = text("project")?;
            let matches: Vec<_> = r.projects.iter().filter(|p| p.name == name).collect();
            ensure!(
                matches.len() == 1,
                "project name missing or ambiguous; use project ID with the CLI"
            );
            let action = Action::ProjectRoot {
                project: matches[0].id.clone(),
                folder: text("folder")?.into(),
            };
            return do_action(core, actor, action).into_result();
        }
        "stop_project" => {
            let runs: Vec<(String, String)> = serde_json::from_value(req["runs"].clone())?;
            ensure!(!runs.is_empty(), "no running sessions were confirmed");
            let r = core.registry()?;
            let name = text("project")?;
            let matches: Vec<_> = r.projects.iter().filter(|p| p.name == name).collect();
            ensure!(
                matches.len() == 1,
                "project name missing or ambiguous; use project ID with the CLI"
            );
            let p = matches[0];
            // Validate the entire snapshot first; stop only those runs, never a replacement run.
            for (name, run) in &runs {
                ensure!(
                    !run.is_empty()
                        && r.agents
                            .iter()
                            .any(|a| &a.name == name && a.project_id == p.id),
                    "confirmed session does not belong to project"
                );
            }
            drop(r);
            let mut stopped = vec![];
            for (name, run) in &runs {
                do_action(
                    core,
                    actor,
                    Action::SessionStop {
                        target: name.clone(),
                        run: Some(run.clone()),
                    },
                )
                .into_result()
                .map(drop)
                .with_context(|| {
                    format!("stopping {name}; already stopped: {}", stopped.join(", "))
                })?;
                stopped.push(name.as_str());
            }
        }
        "restart" | "start" | "remove" | "close" | "end" | "stop" => {
            let name = text("agent")?.to_string();
            let run = req.get("run").and_then(Value::as_str).map(String::from);
            let action = match text("action")? {
                "restart" => Action::SessionRestart {
                    target: name,
                    force: false,
                    new: false,
                    run: None,
                    immediate: false,
                },
                "start" => Action::SessionStart {
                    target: name,
                    new: req.get("new").and_then(Value::as_bool).unwrap_or(false),
                    immediate: false,
                },
                "remove" => Action::SessionRemove { name },
                // What the person closed in the app: a session that is not running; a run that
                // appeared since is not stopped.
                "close" => Action::SessionEnd {
                    name,
                    note: req["note"].as_str().map(String::from),
                    outcome: req["outcome"].as_str().map(String::from),
                    run: Some(String::new()),
                },
                // End a session for good: stop its run (the one the person saw), then close.
                "end" => Action::SessionEnd {
                    name,
                    note: req["note"].as_str().map(String::from),
                    outcome: req["outcome"].as_str().map(String::from),
                    run: run.filter(|r| !r.is_empty()),
                },
                _ => Action::SessionStop { target: name, run },
            };
            let outcome = do_action(core, actor, action);
            let say = outcome.say.clone();
            let value = outcome.into_result()?;
            let mut answer = json!({"say":say});
            if value["project_empty"] == true {
                answer["project_empty"] = json!(true);
                answer["project"] = value["project"].clone();
            }
            return Ok(answer);
        }
        "doc_open" => {
            let action = Action::DocOpen {
                id: text("doc")?.into(),
                read: req.get("read").and_then(Value::as_bool).unwrap_or(true),
            };
            return do_action(core, actor, action).into_result();
        }
        // An agent of another computer writes a note here, where the project is.
        "note" => {
            return do_action(
                core,
                actor,
                Action::Note {
                    project: req["project"].as_str().map(String::from),
                    kind: text("kind")?.to_string(),
                    line: text("line")?.to_string(),
                    by: req["by"].as_str().map(|b| b.chars().take(80).collect()),
                },
            )
            .into_result();
        }
        "doc_read" => {
            let action = Action::DocRead {
                id: text("doc")?.into(),
            };
            return do_action(core, actor, action).into_result();
        }
        "doc_done" => {
            let action = Action::DocDone {
                key: text("doc")?.into(),
                project: None,
            };
            return do_action(core, actor, action)
                .into_result()
                .map(|gone| json!({"done": gone}));
        }
        "doc_close" => {
            let action = Action::DocClose {
                name: text("agent")?.into(),
            };
            do_action(core, actor, action).into_result()?;
        }
        "doc_ask" | "doc_retry" => {
            let ask = if text("action")? == "doc_ask" {
                let event = serde_json::from_value(req["event"].clone()).context("bad question")?;
                crate::action::Ask::New(Box::new(event))
            } else {
                crate::action::Ask::Retry(text("req_id")?.into())
            };
            let action = Action::DocAsk {
                id: text("doc")?.into(),
                ask,
            };
            return do_action(core, actor, action).into_result();
        }
        "new_tab" => {
            let project = text("project")?;
            let root = core
                .registry()?
                .projects
                .iter()
                .find(|p| p.name == project)
                .map(|p| p.root.clone())
                .unwrap_or_default();
            // A session that ended leaves a shell in its own folder (when that is still there).
            let folder = optional("folder");
            let root = if std::path::Path::new(folder).is_dir() {
                folder.to_string()
            } else {
                root
            };
            core.session_add(
                text("name")?,
                std::path::Path::new(&root),
                Some(project),
                vec![bash(), "-l".into()],
                None,
                None,
                None,
                None,
                None,
            )?;
        }
        other => bail!("unknown action {other}"),
    }
    Ok(json!({}))
}

/// What this bridge can do beyond protocol 1's first ops, for a client to look up rather than guess
/// from the version: screens by push (`watch`), the `sessions` event, and layout operations
/// (`layout_ops`, `layout_since`, the `layout` event), and the owner's own arrangement of its
/// projects (`layout_auto`: an app leaves placing sessions to it), the machines it uses
/// (`fleet`: the person's other devices add them), and the person's project and session admin
/// (`admin_v1`: `project_rename`, `project_remove`, `session_rename`), and the folders of this computer
/// the person's reader lists (`folders`: `folder_list`, `doc_browse`), and the pictures of pages, PDFs and images it draws for a
/// viewer on another computer (`doc_picture`: `doc_picture`), and a new project on this computer (`project_add`: `project_add`),
/// and a page of this computer a viewer clicks and types into (`page_live`: `page_live`).
const CAPS: &[&str] = &[
    "attachment_read_v1",
    "pane_snapshot_v1",
    "watch",
    "scroll_buffer_v1",
    "sessions_event",
    "layout_ops",
    "layout_auto",
    "fleet",
    "admin_v1",
    "project_order_v1",
    "notes",
    "folders",
    "doc_picture",
    "project_add",
    "page_live",
    "file_upload",
    "web_session",
    "expected_session",
    crate::web::prompt_receipts::CAPABILITY,
    "artifact_recipient",
];

/// The hello line, sent as soon as the bridge starts. `protocol` stays 1 while what is added is
/// only more: an older app accepts nothing else, and reads past the fields it does not know.
fn hello(core: &Core) -> Value {
    json!({"ev": "hello", "protocol": 1, "host": hostname(), "version": crate::VERSION,
        "machine_id": core.machine_id().ok(), "caps": CAPS, "load": crate::machine::host_load()})
}

pub fn hostname() -> String {
    crate::child_command("hostname")
        .arg("-s")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".into()))
}

/// One input line, at most `MAX_LINE` bytes. `true` marks a longer line, whose tail is dropped so
/// the line after it still reads clean.
fn next_line<R: BufRead>(r: &mut R) -> std::io::Result<Option<(String, bool)>> {
    let mut buf = Vec::new();
    let n = std::io::Read::take(&mut *r, MAX_LINE as u64 + 1).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > MAX_LINE {
        loop {
            let mut rest = Vec::new();
            let n = std::io::Read::take(&mut *r, 8192).read_until(b'\n', &mut rest)?;
            if n == 0 || rest.ends_with(b"\n") {
                break;
            }
        }
        return Ok(Some((String::new(), true)));
    }
    Ok(Some((
        String::from_utf8_lossy(&buf).trim_end().to_string(),
        false,
    )))
}

fn number(req: &Value, name: &str) -> Result<u64> {
    req.get(name)
        .and_then(Value::as_u64)
        .with_context(|| format!("missing {name}"))
}

fn small(req: &Value, name: &str) -> Result<u16> {
    let n = number(req, name)?;
    u16::try_from(n).with_context(|| format!("{name} is too large"))
}

/// One request line: the op object with its id.
fn request_line(id: u64, op: &Value) -> String {
    let mut map = match op {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    };
    map.insert("id".into(), json!(id));
    Value::Object(map).to_string()
}

/// One answer line: the id and `ok`, plus what the op returned or why it failed.
fn answer(id: Option<u64>, result: Result<Value>) -> Value {
    let mut map = Map::new();
    map.insert("id".into(), json!(id));
    match result {
        Ok(extra) => {
            map.insert("ok".into(), json!(true));
            if let Value::Object(fields) = extra {
                for (k, v) in fields {
                    map.insert(k, v);
                }
            }
        }
        Err(e) => {
            map.insert("ok".into(), json!(false));
            map.insert("error".into(), json!(format!("{e:#}")));
        }
    }
    Value::Object(map)
}

/// Read a hello line: the event name, and protocol 1 or 2 (2 is for a change an older client could
/// not take; this one already accepts it, so it can come without shutting anyone out).
fn hello_ok(line: &str) -> Result<Hello> {
    let v: Value = serde_json::from_str(line).context("not json")?;
    ensure!(
        v.get("ev").and_then(Value::as_str) == Some("hello"),
        "not a hello"
    );
    ensure!(
        matches!(v.get("protocol").and_then(Value::as_u64), Some(1 | 2)),
        "protocol is not 1 or 2"
    );
    Ok(Hello {
        // An older bridge says neither: no id, and the capabilities its version had.
        machine_id: v
            .get("machine_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        caps: v["caps"].as_array().map_or_else(
            || vec!["watch".to_string()],
            |c| {
                c.iter()
                    .filter_map(|x| Some(x.as_str()?.to_string()))
                    .collect()
            },
        ),
        host: v
            .get("host")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        version: v
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    })
}

/// Where a `Remote` stands. `down` keeps the reason so a caller can show it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteState {
    Connecting,
    Up,
    Down(String),
}

/// What the bridge said about itself in the hello.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hello {
    pub host: String,
    pub version: String,
    /// The computer's install id ("" from an older bridge).
    pub machine_id: String,
    pub caps: Vec<String>,
}

/// A connection to one `pctl bridge` on another computer. Everything that can block runs on its
/// own threads: `request` returns at once and never waits for the answer, so the app's drawing
/// thread can call it.
pub struct Remote {
    target: String,
    read_only: bool,
    /// `screen`, `changed` and `sessions` events of the bridge, from every connection this Remote
    /// has had.
    events: Mutex<mpsc::Receiver<Value>>,
    events_tx: mpsc::Sender<Value>,
    /// Counts connections: a watch belongs to the one that got it.
    generation: AtomicU64,
    /// Told whenever a line comes in (`true`: a pushed event, `false`: an answer), so the app can
    /// sleep until something arrives instead of looking every few ms.
    waker: Waker,
    /// The current connection. Only `reconnect` swaps it, and the old one goes down first.
    inner: Mutex<Arc<Inner>>,
}

/// Shared by a `Remote` and every connection it has had.
pub type Waker = Arc<Mutex<Option<Arc<dyn Fn(bool) + Send + Sync>>>>;

struct Inner {
    state: Mutex<RemoteState>,
    hello: Mutex<Option<Hello>>,
    pending: Mutex<HashMap<u64, Pending>>,
    deadlines: Option<std::sync::Condvar>,
    next_id: AtomicU64,
    /// Requests go to the writer thread, so a full pipe never blocks the caller.
    lines: Mutex<Option<mpsc::Sender<String>>>,
    child: Mutex<Option<Child>>,
    started: Instant,
    /// Where lines with an `ev` and no id go (the `screen`, `changed` and `sessions` events).
    events: Option<mpsc::Sender<Value>>,
    waker: Waker,
}

struct Pending {
    tx: mpsc::Sender<Result<Value>>,
    started: Instant,
    /// How long this request may wait; None: the usual `ANSWER_WITHIN`.
    within: Option<Duration>,
}

/// A mutex we own: a thread that panicked while holding it cannot have left our simple values in a
/// state that needs guarding, so take the lock back instead of panicking again.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Remote {
    /// Start a bridge on `target` over ssh. Returns as soon as ssh exists; the hello is read on a
    /// background thread within 10 s, or the connection goes down.
    pub fn connect(target: &str) -> Result<Remote> {
        Remote::connect_with(&env_ssh(), &env_bin(), target)
    }

    pub(crate) fn conversation(target: &str) -> Result<Remote> {
        Self::connect_mode(&env_ssh(), &env_bin(), target, true)
    }

    fn connect_with(ssh: &str, bin: &str, target: &str) -> Result<Remote> {
        Self::connect_mode(ssh, bin, target, false)
    }

    fn connect_mode(ssh: &str, bin: &str, target: &str, read_only: bool) -> Result<Remote> {
        let (events_tx, events) = mpsc::channel();
        let waker = Waker::default();
        Ok(Remote {
            target: target.to_string(),
            read_only,
            events: Mutex::new(events),
            inner: Mutex::new(Inner::spawn_with(
                ssh,
                bin,
                target,
                read_only,
                Some(events_tx.clone()),
                waker.clone(),
            )?),
            events_tx,
            generation: AtomicU64::new(1),
            waker,
        })
    }

    pub fn target(&self) -> &str {
        &self.target
    }

    pub fn state(&self) -> RemoteState {
        lock(&current(&self.inner).state).clone()
    }

    pub fn hello(&self) -> Option<Hello> {
        lock(&current(&self.inner).hello).clone()
    }

    /// Wait for the hello or for the connection to fail, at most `within`.
    pub fn wait_ready(&self, within: Duration) -> RemoteState {
        let deadline = Instant::now() + within;
        loop {
            match self.state() {
                RemoteState::Connecting if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(25))
                }
                state => return state,
            }
        }
    }

    /// Send one request. `op` is a JSON object holding an `"op"`; the id is added here. The answer
    /// (whose `ok` may be false) arrives on the returned channel within 5 s, else the request fails
    /// with `timeout`. A connection already down fails at once.
    pub fn request(&self, op: Value) -> mpsc::Receiver<Result<Value>> {
        current(&self.inner).request(op, None)
    }

    /// Like `request`, for an op that may take longer than 5 s (restarting an agent waits for it).
    pub fn request_within(&self, op: Value, within: Duration) -> mpsc::Receiver<Result<Value>> {
        current(&self.inner).request(op, Some(within))
    }

    /// Start a new connection over the same target. Pending requests on the old one fail.
    pub fn reconnect(&self) -> Result<()> {
        self.replace(Inner::spawn_with(
            &env_ssh(),
            &env_bin(),
            &self.target,
            self.read_only,
            Some(self.events_tx.clone()),
            self.waker.clone(),
        )?);
        Ok(())
    }

    #[cfg(test)]
    fn reconnect_with(&self, ssh: &str, bin: &str) -> Result<()> {
        self.replace(Inner::spawn_with(
            ssh,
            bin,
            &self.target,
            self.read_only,
            Some(self.events_tx.clone()),
            self.waker.clone(),
        )?);
        Ok(())
    }

    /// Call `f(true)` when an event is pushed and `f(false)` when an answer comes in, from the
    /// reader thread (keep it short).
    pub fn set_waker(&self, f: Arc<dyn Fn(bool) + Send + Sync>) {
        *lock(&self.waker) = Some(f);
    }

    /// The events that came in since the last call, oldest first.
    pub fn events(&self) -> Vec<Value> {
        let rx = lock(&self.events);
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    /// Which connection this is: it changes with every `reconnect`, so a caller can tell that what
    /// it told the bridge (a watch) is gone.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    fn replace(&self, next: Arc<Inner>) -> Arc<Inner> {
        self.generation.fetch_add(1, Ordering::Relaxed);
        let old = std::mem::replace(&mut *lock(&self.inner), next);
        old.down("reconnected");
        old
    }
}

impl Drop for Remote {
    /// The bridge sees its stdin close and exits; the ssh child is killed and reaped so nothing is
    /// left behind.
    fn drop(&mut self) {
        lock(&self.inner).down("closed");
    }
}

fn current(inner: &Mutex<Arc<Inner>>) -> Arc<Inner> {
    lock(inner).clone()
}

/// The ssh program to run: `$PCTL_SSH`, else `ssh` on PATH. Tests point this at a fake ssh.
pub fn env_ssh() -> String {
    std::env::var("PCTL_SSH").unwrap_or_else(|_| "ssh".into())
}

/// The remote program name, like `--host`: `$PCTL_REMOTE_BIN`, else `pctl`.
fn env_bin() -> String {
    std::env::var("PCTL_REMOTE_BIN").unwrap_or_else(|_| "pctl".into())
}

impl Inner {
    fn spawn_with(
        ssh: &str,
        bin: &str,
        target: &str,
        read_only: bool,
        events: Option<mpsc::Sender<Value>>,
        waker: Waker,
    ) -> Result<Arc<Inner>> {
        let line = if read_only {
            format!(
                "env PCTL_BRIDGE_READ_ONLY=1 {} bridge",
                crate::shell_quote(bin)
            )
        } else {
            format!("{} bridge", crate::shell_quote(bin))
        };
        let mut command = crate::child_command(ssh);
        command
            .args([
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "ServerAliveInterval=10",
                "-o",
                "ServerAliveCountMax=3",
                "--",
                target,
                &line,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Never read: a pipe nobody drains would block ssh. The reason for a failure is the
            // state, not ssh's message.
            .stderr(Stdio::null());
        #[cfg(not(test))]
        let spawned = command.spawn();
        #[cfg(test)]
        let spawned = tests::retry_spawn(|| command.spawn());
        let mut child = spawned.with_context(|| format!("cannot run {ssh}"))?;
        let stdin = child.stdin.take().context("ssh child has no stdin")?;
        let stdout = child.stdout.take().context("ssh child has no stdout")?;
        let inner = Arc::new(Inner {
            state: Mutex::new(RemoteState::Connecting),
            hello: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            deadlines: read_only.then(std::sync::Condvar::new),
            next_id: AtomicU64::new(1),
            lines: Mutex::new(None),
            child: Mutex::new(Some(child)),
            started: Instant::now(),
            events,
            waker,
        });
        let (tx, rx) = mpsc::channel::<String>();
        *lock(&inner.lines) = Some(tx);
        let _ = thread::spawn({
            let inner = inner.clone();
            move || writer(inner, stdin, rx)
        });
        let _ = thread::spawn({
            let inner = inner.clone();
            move || reader(inner, stdout)
        });
        let _ = thread::spawn({
            let inner = inner.clone();
            move || {
                if read_only {
                    conversation_sweeper(inner)
                } else {
                    sweeper(inner)
                }
            }
        });
        Ok(inner)
    }

    fn is_down(&self) -> bool {
        matches!(*lock(&self.state), RemoteState::Down(_))
    }

    fn request(&self, op: Value, within: Option<Duration>) -> mpsc::Receiver<Result<Value>> {
        let (tx, rx) = mpsc::channel();
        if let RemoteState::Down(reason) = lock(&self.state).clone() {
            let _ = tx.send(Err(anyhow!("down: {reason}")));
            return rx;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        lock(&self.pending).insert(
            id,
            Pending {
                tx,
                started: Instant::now(),
                within,
            },
        );
        if let Some(ready) = &self.deadlines {
            ready.notify_one();
        }
        if !self.write(id, op) {
            self.fail(id, "the ssh connection is closed");
        }
        rx
    }

    fn write(&self, id: u64, op: Value) -> bool {
        let line = request_line(id, &op);
        lock(&self.lines)
            .as_ref()
            .is_some_and(|tx| tx.send(line).is_ok())
    }

    fn fail(&self, id: u64, reason: &str) {
        if let Some(e) = lock(&self.pending).remove(&id) {
            let _ = e.tx.send(Err(anyhow!("{reason}")));
            if let Some(ready) = &self.deadlines {
                ready.notify_one();
            }
        }
    }

    /// Match one answer line to its request. An answer nobody waits for is dropped.
    fn route(&self, line: &str) {
        let Ok(answer) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let wake = |pushed: bool| {
            let f = lock(&self.waker).clone();
            if let Some(f) = f {
                f(pushed);
            }
        };
        let Some(id) = answer.get("id").and_then(Value::as_u64) else {
            if matches!(
                answer["ev"].as_str(),
                Some("screen" | "changed" | "sessions" | "layout")
            ) && let Some(tx) = &self.events
            {
                let _ = tx.send(answer);
                wake(true);
            }
            return;
        };
        if let Some(e) = lock(&self.pending).remove(&id) {
            let _ = e.tx.send(Ok(answer));
            if let Some(ready) = &self.deadlines {
                ready.notify_one();
            }
            wake(false);
        }
    }

    fn expire(&self, after: Duration) {
        let now = Instant::now();
        let old: Vec<u64> = lock(&self.pending)
            .iter()
            .filter(|(_, e)| now.duration_since(e.started) >= e.within.unwrap_or(after))
            .map(|(id, _)| *id)
            .collect();
        for id in old {
            self.fail(id, &format!("timeout: no answer in {} s", after.as_secs()));
        }
    }

    /// One ending, so the reader, the writer and a drop cannot race into two: fail everything,
    /// stop the writer, then kill and reap the ssh child.
    fn down(&self, reason: &str) {
        {
            let mut state = lock(&self.state);
            if matches!(*state, RemoteState::Down(_)) {
                return;
            }
            *state = RemoteState::Down(reason.to_string());
        }
        let pending: Vec<Pending> = lock(&self.pending).drain().map(|(_, e)| e).collect();
        if let Some(ready) = &self.deadlines {
            ready.notify_one();
        }
        for e in pending {
            let _ = e.tx.send(Err(anyhow!("down: {reason}")));
        }
        lock(&self.lines).take();
        if let Some(mut child) = lock(&self.child).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn set_up(&self, hello: Hello) {
        *lock(&self.hello) = Some(hello);
        *lock(&self.state) = RemoteState::Up;
        if let Some(ready) = &self.deadlines {
            let _pending = lock(&self.pending);
            ready.notify_one();
        }
    }
}

fn reader(inner: Arc<Inner>, stdout: ChildStdout) {
    let mut out = BufReader::new(stdout);
    let mut first = String::new();
    match out.read_line(&mut first) {
        Ok(0) => return inner.down("eof before the hello"),
        Ok(_) => {}
        Err(e) => return inner.down(&format!("read: {e}")),
    }
    match hello_ok(&first) {
        Ok(hello) => inner.set_up(hello),
        Err(e) => return inner.down(&format!("hello: {e}")),
    }
    let mut line = String::new();
    loop {
        line.clear();
        match Read::take(&mut out, 12 * 1024 * 1024 + 1).read_line(&mut line) {
            Ok(0) => return inner.down("eof"),
            Ok(_) if line.len() > 12 * 1024 * 1024 || !line.ends_with('\n') => {
                return inner.down("oversize bridge reply");
            }
            Ok(_) => inner.route(&line),
            Err(e) => return inner.down(&format!("read: {e}")),
        }
    }
}

fn writer(inner: Arc<Inner>, mut stdin: ChildStdin, rx: mpsc::Receiver<String>) {
    for line in rx {
        if writeln!(stdin, "{line}")
            .and_then(|_| stdin.flush())
            .is_err()
        {
            inner.down("write: the ssh connection is closed");
            return;
        }
    }
}

// A retained read connection has no periodic work when no request is waiting.
fn conversation_sweeper(inner: Arc<Inner>) {
    let ready = inner
        .deadlines
        .as_ref()
        .expect("read connections have a deadline condition variable");
    let mut pending = lock(&inner.pending);
    loop {
        if inner.is_down() {
            return;
        }
        let now = Instant::now();
        let connecting = matches!(*lock(&inner.state), RemoteState::Connecting);
        if connecting && inner.started.elapsed() >= HELLO_WITHIN {
            drop(pending);
            inner.down("hello: no answer within 10 s");
            return;
        }
        let old: Vec<u64> = pending
            .iter()
            .filter(|(_, e)| {
                now.saturating_duration_since(e.started) >= e.within.unwrap_or(ANSWER_WITHIN)
            })
            .map(|(id, _)| *id)
            .collect();
        if !old.is_empty() {
            let expired: Vec<_> = old
                .into_iter()
                .filter_map(|id| pending.remove(&id))
                .collect();
            drop(pending);
            for entry in expired {
                let _ = entry.tx.send(Err(anyhow!(
                    "timeout: no answer in {} s",
                    ANSWER_WITHIN.as_secs()
                )));
            }
            pending = lock(&inner.pending);
            continue;
        }
        let hello = connecting.then(|| HELLO_WITHIN.saturating_sub(inner.started.elapsed()));
        let next = pending
            .values()
            .map(|e| {
                e.within
                    .unwrap_or(ANSWER_WITHIN)
                    .saturating_sub(now.saturating_duration_since(e.started))
            })
            .chain(hello)
            .min();
        pending = if let Some(left) = next {
            ready
                .wait_timeout(pending, left)
                .unwrap_or_else(|e| e.into_inner())
                .0
        } else {
            ready.wait(pending).unwrap_or_else(|e| e.into_inner())
        };
    }
}

fn sweeper(inner: Arc<Inner>) {
    loop {
        thread::sleep(Duration::from_millis(100));
        if inner.is_down() {
            return;
        }
        if matches!(*lock(&inner.state), RemoteState::Connecting)
            && inner.started.elapsed() >= HELLO_WITHIN
        {
            return inner.down("hello: no answer within 10 s");
        }
        inner.expire(ANSWER_WITHIN);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uploads_are_private_bounded_ordered_and_confined() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("state"), "tmux".into()).unwrap();
        let project = core.register_project("example", d.path()).unwrap();
        let agent = core
            .register_agent(
                &project.id,
                "worker",
                d.path(),
                vec!["codex".into()],
                "generic",
            )
            .unwrap();
        let mut r = core.registry().unwrap();
        r.runs.push(
            serde_json::from_value(json!({"id":"run","agent_id":agent.id,
            "project_id":project.id,"server_instance":r.server_instance,"session":"$0",
            "pane":"%0","window":"@0","pid":"0","process_start":"0","started_at":0}))
            .unwrap(),
        );
        core.save(&r).unwrap();
        let ask = |mut req: Value| {
            req["agent"] = json!("worker");
            req["run"] = json!("run");
            file_upload(&core, &req)
        };
        assert!(ask(json!({"action":"begin","filename":"a","bytes":MAX_UPLOAD+1})).is_err());
        let begun =
            ask(json!({"action":"begin","filename":"../../outside\nname.txt","bytes":3})).unwrap();
        let id = begun["upload"].as_str().unwrap();
        assert!(!id.contains('/') && !id.contains('\n'));
        assert!(ask(json!({"action":"put","upload":id,"offset":1,"data":"YWJj"})).is_err());
        assert!(ask(json!({"action":"put","upload":id,"offset":0,"data":"!"})).is_err());
        ask(json!({"action":"put","upload":id,"offset":0,"data":"YWJj"})).unwrap();
        assert!(ask(json!({"action":"finish","upload":id,"bytes":2})).is_err());
        let done = ask(json!({"action":"finish","upload":id,"bytes":3})).unwrap();
        let path = PathBuf::from(done["path"].as_str().unwrap());
        assert_eq!(
            path.parent().unwrap(),
            core.state.join("uploads").join(&agent.id)
        );
        assert_eq!(fs::read(&path).unwrap(), b"abc");
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(
            path.parent()
                .unwrap()
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert!(ask(json!({"action":"remove","upload":"../outside"})).is_err());
        ask(json!({"action":"remove","upload":id})).unwrap();
        assert!(!path.exists());
        assert_eq!(
            ask(json!({"action":"remove","upload":id})).unwrap()["retained"],
            false
        );
        let retained = ask(json!({"action":"begin","filename":"retained.txt","bytes":1})).unwrap();
        let retained = retained["upload"].as_str().unwrap();
        ask(json!({"action":"put","upload":retained,"offset":0,"data":"eA=="})).unwrap();
        let retained_path = ask(json!({"action":"finish","upload":retained,"bytes":1})).unwrap();
        let retained_path = PathBuf::from(retained_path["path"].as_str().unwrap());
        let message = json!({"run":"run","uploads":[retained]});
        assert!(
            with_uploads(&core, "worker", &message, |_| bail!("blocked: no delivery")).is_err()
        );
        assert!(
            with_uploads(&core, "worker", &message, |_| bail!(
                "outcome_unknown: check the session"
            ))
            .is_err()
        );
        assert_eq!(fs::read(&retained_path).unwrap(), b"x");
        assert!(with_uploads(&core, "worker", &message, |_| panic!("must not resend")).is_err());
        assert_eq!(
            ask(json!({"action":"remove","upload":retained})).unwrap()["retained"],
            true
        );
        File::open(&retained_path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        cleanup_uploads(&core).unwrap();
        assert!(retained_path.exists());
        fs::remove_file(retained_path).unwrap();
        let interrupted =
            ask(json!({"action":"begin","filename":"interrupted.txt","bytes":0})).unwrap();
        let interrupted = interrupted["upload"].as_str().unwrap();
        let interrupted_path =
            ask(json!({"action":"finish","upload":interrupted,"bytes":0})).unwrap();
        let interrupted_path = PathBuf::from(interrupted_path["path"].as_str().unwrap());
        let message = json!({"run":"run","uploads":[interrupted]});
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = with_uploads(&core, "worker", &message, |_| panic!("sender interrupted"));
            }))
            .is_err()
        );
        File::open(&interrupted_path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        cleanup_uploads(&core).unwrap();
        assert!(interrupted_path.exists());
        fs::remove_file(interrupted_path).unwrap();
        let part = ask(json!({"action":"begin","filename":"big.bin","bytes":MAX_UPLOAD})).unwrap();
        let part = core
            .state
            .join("uploads")
            .join(&agent.id)
            .join(format!(".{}.part", part["upload"].as_str().unwrap()));
        OpenOptions::new()
            .write(true)
            .open(&part)
            .unwrap()
            .set_len(MAX_UPLOAD as u64)
            .unwrap();
        let id = part
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .trim_start_matches('.')
            .trim_end_matches(".part");
        assert!(
            ask(json!({"action":"put","upload":id,"offset":MAX_UPLOAD,"data":"YQ=="})).is_err()
        );
        ask(json!({"action":"remove","upload":id})).unwrap();
        let folder = core.state.join("uploads").join(&agent.id);
        for name in [".pending.json", ".lock"] {
            fs::remove_file(folder.join(name)).unwrap();
        }
        fs::remove_dir(&folder).unwrap();
        symlink(d.path(), &folder).unwrap();
        assert!(ask(json!({"action":"begin","filename":"escape","bytes":0})).is_err());
        fs::remove_file(folder).unwrap();
        r.runs.clear();
        core.save(&r).unwrap();
        assert!(ask(json!({"action":"begin","filename":"stale","bytes":0})).is_err());
    }

    #[test]
    fn a_viewer_name_is_short_and_plain_or_refused() {
        assert_eq!(viewer_of(&json!({})).unwrap(), "");
        assert_eq!(viewer_of(&json!({"viewer": "w12"})).unwrap(), "w12");
        for bad in ["../x", "w/1", "a.json", &"w".repeat(17)] {
            assert!(viewer_of(&json!({ "viewer": bad })).is_err(), "{bad}");
        }
    }

    #[test]
    fn scroll_range_is_the_old_window_and_holds_at_the_extremes() {
        // The window before it was shared: anchor = max(pane - view, 0), then `scroll` above it.
        for (pane_h, h, scroll) in [
            (50, 20, 3),
            (10, 20, 0),
            (10, 20, 7),
            (40, 40, 1),
            (0, 2, 5),
        ] {
            let anchor = (pane_h - i64::from(h)).max(0);
            let old = (
                anchor - scroll as i64,
                anchor + i64::from(h) - 1 - scroll as i64,
            );
            assert_eq!(
                scroll_range(pane_h, h, scroll),
                old,
                "{pane_h} {h} {scroll}"
            );
        }
        assert_eq!(scroll_range(i64::MAX, u16::MAX, 0).1, i64::MAX - 1);
        assert_eq!(scroll_range(0, 0, usize::MAX), (i64::MIN + 1, i64::MIN));
        assert_eq!(
            scroll_range(i64::MIN, u16::MAX, 1),
            (-1, i64::from(u16::MAX) - 2)
        );
        assert_eq!(scroll_range(i64::MAX, 1, usize::MAX).0, -1);
    }

    // Serialize script writes, spawns/reconnects and cleanup, not just publication of the path.
    static FAKE_SSH_TEST_LOCK: Mutex<()> = Mutex::new(());

    // Other test modules can fork without our fixture lock and briefly inherit a writer fd.
    pub(super) fn retry_spawn<T>(
        mut spawn: impl FnMut() -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        for attempt in 0..10 {
            match spawn() {
                Err(e) if e.raw_os_error() == Some(26) && attempt < 9 => {
                    thread::sleep(Duration::from_millis(10)); // ETXTBSY on Linux/macOS.
                }
                result => return result,
            }
        }
        unreachable!("the final attempt always returns")
    }

    #[test]
    fn spawn_retry_is_bounded_and_only_retries_text_file_busy() {
        let mut calls = 0;
        let value = retry_spawn(|| {
            calls += 1;
            if calls < 3 {
                Err(std::io::Error::from_raw_os_error(26))
            } else {
                Ok(7)
            }
        })
        .expect("transient busy clears");
        assert_eq!((value, calls), (7, 3));
        calls = 0;
        let error = retry_spawn::<()>(|| {
            calls += 1;
            Err(std::io::Error::from_raw_os_error(13))
        })
        .expect_err("permission errors are not retried");
        assert_eq!((error.raw_os_error(), calls), (Some(13), 1));
        calls = 0;
        let error = retry_spawn::<()>(|| {
            calls += 1;
            Err(std::io::Error::from_raw_os_error(26))
        })
        .expect_err("persistent busy stops at the bound");
        assert_eq!((error.raw_os_error(), calls), (Some(26), 10));
    }

    /// An Inner with no ssh behind it: the writer queue is ours to read, the child is absent.
    fn bare() -> (Arc<Inner>, mpsc::Receiver<String>) {
        bare_in(RemoteState::Up, Instant::now())
    }

    fn bare_in(state: RemoteState, started: Instant) -> (Arc<Inner>, mpsc::Receiver<String>) {
        let (tx, rx) = mpsc::channel();
        (
            Arc::new(Inner {
                state: Mutex::new(state),
                hello: Mutex::new(None),
                pending: Mutex::new(HashMap::new()),
                deadlines: None,
                next_id: AtomicU64::new(1),
                lines: Mutex::new(Some(tx)),
                child: Mutex::new(None),
                started,
                events: None,
                waker: Waker::default(),
            }),
            rx,
        )
    }

    #[test]
    fn conversation_deadlines_wake_for_replies_requests_and_close() {
        let (mut inner, _sent) = bare();
        Arc::get_mut(&mut inner).unwrap().deadlines = Some(std::sync::Condvar::new());
        let (done, ended) = mpsc::channel();
        let reader = inner.clone();
        thread::spawn(move || {
            conversation_sweeper(reader);
            let _ = done.send(());
        });
        let first = inner.request(json!({"op":"read"}), Some(Duration::from_millis(20)));
        inner.route(r#"{"id":1,"ok":true}"#);
        let reply = first.recv_timeout(Duration::from_secs(1));
        let second = inner.request(json!({"op":"read"}), Some(Duration::from_millis(20)));
        let expired = second.recv_timeout(Duration::from_secs(1));
        inner.down("test closed");
        assert!(
            ended.recv_timeout(Duration::from_secs(1)).is_ok(),
            "closing wakes the idle deadline waiter"
        );
        assert!(reply.unwrap().unwrap()["ok"] == true);
        assert!(
            expired
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("timeout")
        );
    }

    /// A stand-in for ssh: a script that ignores its options, target and command and runs `body`.
    fn fake_ssh(dir: &tempfile::TempDir, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.path().join("ssh");
        let staged = dir.path().join("ssh.next");
        std::fs::write(&staged, format!("#!/bin/sh\n{body}\n")).expect("write the fake ssh");
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        std::fs::rename(staged, &path).expect("publish the fake ssh");
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn fake_ssh_publishes_a_new_file_instead_of_overwriting_readers() {
        let _fixture = lock(&FAKE_SSH_TEST_LOCK);
        let dir = tempfile::tempdir().expect("temp dir");
        let path = fake_ssh(&dir, "echo first");
        let mut old = std::fs::File::open(&path).expect("open the previous script");
        fake_ssh(&dir, "echo replacement");
        let mut text = String::new();
        std::io::Read::read_to_string(&mut old, &mut text).expect("read the previous script");
        assert!(
            text.contains("echo first"),
            "the old inode was overwritten: {text}"
        );
        assert!(
            std::fs::read_to_string(path)
                .expect("new script")
                .contains("echo replacement")
        );
    }

    /// A hello line, as the bridge sends it.
    fn hello_line() -> String {
        json!({"ev": "hello", "protocol": 1, "host": "other", "version": "9.9.9"}).to_string()
    }

    fn wait_for_state(remote: &Remote, want: impl Fn(&RemoteState) -> bool) -> RemoteState {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let state = remote.state();
            if want(&state) || Instant::now() >= deadline {
                return state;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// A pid that has been reaped is no longer visible to ps.
    fn is_gone(pid: &str) -> bool {
        !crate::child_command("/bin/ps")
            .args(["-p", pid])
            .output()
            .is_ok_and(|o| o.status.success())
    }

    #[test]
    fn a_hello_puts_the_connection_up_and_the_drop_leaves_no_child() {
        let _fixture = lock(&FAKE_SSH_TEST_LOCK);
        let dir = tempfile::tempdir().expect("temp dir");
        let pid_file = dir.path().join("pid");
        let ssh = fake_ssh(
            &dir,
            &format!(
                "echo $$ > {}\nprintf '%s\\n' '{}'\nexec sleep 30",
                pid_file.display(),
                hello_line()
            ),
        );
        let remote = Remote::connect_with(&ssh, "pctl", "somewhere").expect("start the fake ssh");
        assert_eq!(
            wait_for_state(&remote, |s| *s == RemoteState::Up),
            RemoteState::Up
        );
        assert_eq!(
            remote.hello(),
            Some(Hello {
                host: "other".into(),
                version: "9.9.9".into(),
                machine_id: String::new(),
                caps: vec!["watch".into()],
            })
        );
        let pid = std::fs::read_to_string(&pid_file).expect("the child's pid");
        let pid = pid.trim().to_string();
        assert!(!is_gone(&pid), "the fake ssh should still be running");
        drop(remote);
        assert!(is_gone(&pid), "the ssh child must be killed and reaped");
    }

    #[test]
    fn a_reconnect_starts_again_and_the_old_child_is_gone() {
        let _fixture = lock(&FAKE_SSH_TEST_LOCK);
        let dir = tempfile::tempdir().expect("temp dir");
        let ssh = fake_ssh(
            &dir,
            &format!(
                "echo $$ >> {}/pids\nprintf '%s\\n' '{}'\nexec sleep 30",
                dir.path().display(),
                hello_line()
            ),
        );
        let remote = Remote::connect_with(&ssh, "pctl", "somewhere").expect("start the fake ssh");
        assert_eq!(
            wait_for_state(&remote, |s| *s == RemoteState::Up),
            RemoteState::Up
        );
        remote.reconnect_with(&ssh, "pctl").expect("reconnect");
        assert_eq!(
            wait_for_state(&remote, |s| *s == RemoteState::Up),
            RemoteState::Up
        );
        let pids: Vec<String> = std::fs::read_to_string(dir.path().join("pids"))
            .expect("pids")
            .lines()
            .map(String::from)
            .collect();
        assert_eq!(pids.len(), 2, "two connections were started");
        assert!(is_gone(&pids[0]), "the first child must be gone");
        assert!(!is_gone(&pids[1]), "the second child is the live one");
    }

    #[test]
    fn a_layout_change_is_told_though_the_folder_keeps_its_time_on_a_coarse_clock() {
        let d = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(d.path()).unwrap();
        std::fs::create_dir(base.join("p")).unwrap();
        let core = Core::new(base.join("s"), "tmux".into()).unwrap();
        let p = core.register_project("p", &base.join("p")).unwrap().id;
        let rename = |id: &str, name: &str| json!({"id": id, "kind": "tab.rename", "args": {"tab": "t", "name": name}, "actor": "person", "device": "a"});
        let new = json!({"id": "n", "kind": "tab.new", "args": {"tab": "t", "name": "x", "cell": "c"}, "actor": "person", "device": "a"});
        core.layout_apply(&p, &[new], false).unwrap();
        let mut push = LayoutPush::default();
        assert!(push.tick(&core).is_empty(), "the first look only learns");
        core.layout_apply(&p, &[rename("r1", "one")], false)
            .unwrap();
        let first = push.tick(&core);
        assert_eq!(first.len(), 1);
        assert_eq!(
            (first[0]["seq"].as_u64(), first[0]["ops"][0]["id"].as_str()),
            (Some(2), Some("r1"))
        );
        // A second write inside the same clock tick: the folder keeps the first one's time.
        let dir = core.state.join("layout");
        let old = std::fs::metadata(&dir).unwrap().modified().unwrap();
        core.layout_apply(&p, &[rename("r2", "two")], false)
            .unwrap();
        std::fs::File::open(&dir)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().modified().unwrap(), old);
        let second = push.tick(&core);
        assert_eq!(second.len(), 1, "the second write is still told");
        assert_eq!(
            (
                second[0]["seq"].as_u64(),
                second[0]["ops"][0]["id"].as_str()
            ),
            (Some(3), Some("r2"))
        );
        // Nothing new: nothing told.
        assert!(push.tick(&core).is_empty());
    }

    #[test]
    fn a_hello_of_protocol_1_or_2_is_read_with_its_id_and_capabilities() {
        let h = hello_ok(r#"{"ev":"hello","protocol":2,"host":"h","version":"v","machine_id":"m","caps":["watch","x"]}"#).unwrap();
        assert_eq!((h.machine_id.as_str(), h.caps.len()), ("m", 2));
        // An older bridge: no id, and only what its version could do.
        let old = hello_ok(&hello_line()).unwrap();
        assert_eq!(
            (old.machine_id.as_str(), old.caps),
            ("", vec!["watch".to_string()])
        );
        assert!(hello_ok(r#"{"ev":"hello","protocol":3}"#).is_err());
        // This bridge's own hello is protocol 1, which every client accepts.
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "tmux".into()).unwrap();
        let mine = hello(&core);
        assert_eq!(mine["protocol"], 1);
        let h = hello_ok(&mine.to_string()).unwrap();
        assert_eq!(h.machine_id, core.machine_id().unwrap());
        assert!(h.caps.contains(&"sessions_event".to_string()));
    }

    #[test]
    fn a_bad_hello_goes_down_with_its_reason() {
        let _fixture = lock(&FAKE_SSH_TEST_LOCK);
        let dir = tempfile::tempdir().expect("temp dir");
        let ssh = fake_ssh(&dir, "printf 'not json\\n'\nexec sleep 30");
        let remote = Remote::connect_with(&ssh, "pctl", "somewhere").expect("start");
        let state = wait_for_state(&remote, |s| matches!(s, RemoteState::Down(_)));
        assert!(
            matches!(&state, RemoteState::Down(r) if r.starts_with("hello:")),
            "{state:?}"
        );
        assert!(
            remote
                .request(json!({"op": "list"}))
                .try_recv()
                .expect("failed")
                .is_err()
        );
    }

    #[test]
    fn an_eof_before_the_hello_goes_down() {
        let _fixture = lock(&FAKE_SSH_TEST_LOCK);
        let dir = tempfile::tempdir().expect("temp dir");
        let ssh = fake_ssh(&dir, "exit 0");
        let remote = Remote::connect_with(&ssh, "pctl", "somewhere").expect("start");
        let state = wait_for_state(&remote, |s| matches!(s, RemoteState::Down(_)));
        assert!(
            matches!(&state, RemoteState::Down(r) if r.contains("eof before the hello")),
            "{state:?}"
        );
    }

    #[test]
    fn killing_the_bridge_goes_down_and_fails_what_waits() {
        let _fixture = lock(&FAKE_SSH_TEST_LOCK);
        let dir = tempfile::tempdir().expect("temp dir");
        let pid_file = dir.path().join("pid");
        let ssh = fake_ssh(
            &dir,
            &format!(
                "echo $$ > {}\nprintf '%s\\n' '{}'\nexec sleep 30",
                pid_file.display(),
                hello_line()
            ),
        );
        let remote = Remote::connect_with(&ssh, "pctl", "somewhere").expect("start");
        assert_eq!(
            wait_for_state(&remote, |s| *s == RemoteState::Up),
            RemoteState::Up
        );
        let waiting = remote.request(json!({"op": "list"}));
        let pid = std::fs::read_to_string(&pid_file).expect("the child's pid");
        assert!(
            crate::child_command("/bin/kill")
                .args(["-9", pid.trim()])
                .status()
                .expect("kill")
                .success()
        );
        let state = wait_for_state(&remote, |s| matches!(s, RemoteState::Down(_)));
        assert!(
            matches!(&state, RemoteState::Down(r) if r == "eof"),
            "{state:?}"
        );
        assert!(
            waiting
                .recv_timeout(Duration::from_secs(6))
                .expect("an answer")
                .is_err()
        );
        remote.reconnect_with(&ssh, "pctl").expect("reconnect");
        assert_eq!(
            wait_for_state(&remote, |s| *s == RemoteState::Up),
            RemoteState::Up
        );
    }

    #[test]
    fn a_hello_that_never_arrives_times_out() {
        let (inner, _sent) = bare_in(
            RemoteState::Connecting,
            Instant::now() - Duration::from_secs(11),
        );
        let _ = thread::spawn({
            let inner = inner.clone();
            move || sweeper(inner)
        });
        for _ in 0..100 {
            if inner.is_down() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            matches!(&*lock(&inner.state), RemoteState::Down(r) if r.starts_with("hello:")),
            "{:?}",
            lock(&inner.state)
        );
    }

    #[test]
    fn a_request_line_is_one_object_with_its_id() {
        let line = request_line(7, &json!({"op": "list"}));
        let v: Value = serde_json::from_str(&line).expect("a request line is json");
        assert_eq!(v["id"], 7);
        assert_eq!(v["op"], "list");
        assert!(!line.contains('\n'));
    }

    #[test]
    fn an_answer_carries_fields_or_the_error() {
        let ok: Value =
            serde_json::from_str(&answer(Some(3), Ok(json!({"rows": "hi"}))).to_string())
                .expect("json");
        assert_eq!(ok, json!({"id": 3, "ok": true, "rows": "hi"}));
        let bad: Value =
            serde_json::from_str(&answer(None, Err(anyhow!("changed: nope"))).to_string())
                .expect("json");
        assert_eq!(
            bad,
            json!({"id": null, "ok": false, "error": "changed: nope"})
        );
    }

    #[test]
    fn every_line_from_the_bridge_wakes_the_app() {
        let (tx, _rx) = mpsc::channel();
        let (mut inner, _sent) = bare();
        {
            let i = Arc::get_mut(&mut inner).expect("sole owner");
            i.events = Some(tx);
        }
        let wakes = Arc::new(Mutex::new(vec![]));
        let seen = wakes.clone();
        *lock(&inner.waker) = Some(Arc::new(move |pushed| lock(&seen).push(pushed)));
        let _waiting = inner.request(json!({"op": "list"}), None);
        inner.route(r#"{"ev":"screen","key":"1","rev":1}"#);
        inner.route(r#"{"id":1,"ok":true}"#);
        inner.route(r#"{"id":99,"ok":true}"#);
        assert_eq!(
            *lock(&wakes),
            [true, false],
            "an answer nobody waits for wakes nothing"
        );
    }

    #[test]
    fn pushed_events_go_to_the_event_channel_not_to_requests() {
        let (tx, rx) = mpsc::channel();
        let (mut inner, _sent) = bare();
        Arc::get_mut(&mut inner).expect("sole owner").events = Some(tx);
        let waiting = inner.request(json!({"op": "list"}), None);
        inner.route(r#"{"ev":"screen","key":"3","rev":2,"rows":"x"}"#);
        inner.route(r#"{"ev":"changed","key":"4","rev":1}"#);
        inner.route(r#"{"ev":"sessions"}"#);
        inner.route(r#"{"ev":"hello"}"#);
        inner.route("not json");
        assert!(waiting.try_recv().is_err(), "an event answers no request");
        let got: Vec<Value> = rx.try_iter().collect();
        assert_eq!(got.len(), 3);
        assert_eq!(
            (got[0]["ev"].as_str(), got[0]["rev"].as_u64()),
            (Some("screen"), Some(2))
        );
        assert_eq!(got[1]["ev"], "changed");
        assert_eq!(got[2]["ev"], "sessions");
    }

    #[test]
    fn answers_match_their_ids_in_any_order() {
        let (inner, sent) = bare();
        let first = inner.request(json!({"op": "list"}), None);
        let second = inner.request(json!({"op": "paste", "text": "hi"}), None);
        let lines: Vec<String> = sent.try_iter().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("\"id\":1"), "{}", lines[0]);
        assert!(lines[1].contains("\"id\":2"), "{}", lines[1]);
        inner.route(&json!({"id": 2, "ok": true}).to_string());
        inner.route(&json!({"id": 1, "ok": false, "error": "changed: no run"}).to_string());
        let two = second.try_recv().expect("answered").expect("ok");
        assert_eq!(two["id"], 2);
        let one = first.try_recv().expect("answered").expect("ok");
        assert_eq!(one["ok"], false);
        assert_eq!(one["error"], "changed: no run");
        // A second answer for the same id, or an answer nobody waits for, changes nothing.
        inner.route(&json!({"id": 1, "ok": true}).to_string());
        assert!(first.try_recv().is_err());
    }

    #[test]
    fn an_unanswered_request_times_out_and_nothing_waits_forever() {
        let (inner, _sent) = bare();
        let waiting = inner.request(json!({"op": "list"}), None);
        {
            let mut pending = lock(&inner.pending);
            for e in pending.values_mut() {
                e.started = Instant::now() - Duration::from_secs(6);
            }
        }
        inner.expire(ANSWER_WITHIN);
        let error = waiting.try_recv().expect("failed").expect_err("timed out");
        assert!(error.to_string().contains("timeout"), "{error}");
        assert!(lock(&inner.pending).is_empty());
    }

    #[test]
    fn a_down_connection_fails_pending_and_new_requests() {
        let (inner, _sent) = bare();
        let waiting = inner.request(json!({"op": "list"}), None);
        inner.down("eof");
        assert!(waiting.try_recv().expect("failed").is_err());
        assert!(
            inner
                .request(json!({"op": "list"}), None)
                .try_recv()
                .expect("failed")
                .is_err()
        );
        assert!(matches!(lock(&inner.state).clone(), RemoteState::Down(_)));
    }

    #[test]
    fn a_reconnect_goes_down_a_fresh_connection_and_fails_the_old_one() {
        let (old, _sent) = bare();
        let waiting = old.request(json!({"op": "list"}), None);
        let (events_tx, events) = mpsc::channel();
        let remote = Remote {
            read_only: false,
            target: "somewhere".into(),
            inner: Mutex::new(old.clone()),
            events: Mutex::new(events),
            events_tx,
            generation: AtomicU64::new(1),
            waker: Waker::default(),
        };
        let (next, _next_sent) = bare_in(RemoteState::Connecting, Instant::now());
        let gone = remote.replace(next);
        assert_eq!(
            remote.generation(),
            2,
            "a new connection is a new generation"
        );
        assert!(std::ptr::eq(&*gone, &*old));
        assert_eq!(remote.state(), RemoteState::Connecting);
        assert!(waiting.try_recv().expect("failed").is_err());
        assert!(matches!(lock(&old.state).clone(), RemoteState::Down(_)));
    }

    #[test]
    fn a_line_over_1_mib_is_marked_and_its_tail_dropped() {
        let mut input =
            std::io::Cursor::new(format!("{}\n{{\"id\":1}}\n", "x".repeat(MAX_LINE + 10)));
        let (line, over) = next_line(&mut input).expect("read").expect("a line");
        assert!(over && line.is_empty());
        let (line, over) = next_line(&mut input).expect("read").expect("a line");
        assert!(!over);
        assert_eq!(line, "{\"id\":1}");
        assert!(next_line(&mut input).expect("read").is_none());
    }

    #[test]
    fn a_screen_answer_round_trips_into_a_screen() {
        let s = Screen {
            text: "a\nb".into(),
            cursor: Some((3, 1)),
            size: (80, 24),
            history: 7,
            alt: true,
            mouse: true,
            sgr: true,
        };
        let answer = json!({
            "rows": s.text, "history": s.history,
            "cursor": [3, 1], "size": [80, 24], "alt": true, "mouse": true, "sgr": true,
        });
        assert_eq!(Screen::from_answer(&answer), s);
        let hidden = json!({"rows": "", "history": 0, "cursor": null, "size": [1, 1]});
        assert_eq!(Screen::from_answer(&hidden).cursor, None);
    }
    #[test]
    fn a_person_typing_leaves_the_list_inputs_as_they_were_a_kept_tell_does_not() {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("state"), "tmux".into()).unwrap();
        let project = core.register_project("p", d.path()).unwrap();
        let a = core
            .register_agent(
                &project.id,
                "worker",
                d.path(),
                vec!["sh".into()],
                "generic",
            )
            .unwrap();
        let mut r = core.registry().unwrap();
        let pid = std::process::id().to_string();
        r.runs.push(crate::Run {
            extra: Default::default(),
            id: "run".into(),
            agent_id: a.id.clone(),
            project_id: project.id.clone(),
            server_instance: r.server_instance.clone(),
            session: "$0".into(),
            pane: "%0".into(),
            window: "@0".into(),
            pid: pid.clone(),
            process_start: crate::process_start(&pid).unwrap(),
            started_at: crate::now(),
            running_build: None,
            context_at_start: None,
            context_now: None,
        });
        core.save(&r).unwrap();
        let before = inputs_signature(&core);
        core.refresh_pane_input("%0", "run").unwrap();
        assert!(core.state.join("refresh-observe.json").exists());
        assert_eq!(inputs_signature(&core), before);
        crate::tellq::push(&core.state, "worker", "run", "hello").unwrap();
        let kept = inputs_signature(&core);
        assert_ne!(kept, before);
        let queue = core.state.join("tell").join("queue").join("worker");
        for e in std::fs::read_dir(&queue).unwrap() {
            std::fs::remove_file(e.unwrap().path()).unwrap();
        }
        assert_ne!(inputs_signature(&core), kept, "a sent tell is a change too");
    }
    #[test]
    fn project_management_refuses_ambiguous_names_and_empty_stop_selectors() {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("state"), "tmux".into()).unwrap();
        let first = core.register_project("duplicate", d.path()).unwrap();
        core.register_project("duplicate", d.path()).unwrap();
        for action in ["project_info", "project_root", "stop_project"] {
            let req = json!({"action":action, "project":"duplicate", "folder":d.path(), "runs":[["no-agent", "run"]]});
            assert!(
                act(&core, &req)
                    .unwrap_err()
                    .to_string()
                    .contains("ambiguous")
            );
        }
        assert_eq!(core.registry().unwrap().projects[0].id, first.id);
        assert!(
            act(
                &core,
                &json!({"action":"stop_project","project":"duplicate","runs":[]})
            )
            .unwrap_err()
            .to_string()
            .contains("no running sessions")
        );
        assert!(
            act(
                &core,
                &json!({"action":"project_root","project":"duplicate","folder":"relative"})
            )
            .unwrap_err()
            .to_string()
            .contains("absolute")
        );
    }
    #[test]
    fn pointer_classification_never_accepts_text_or_submission_keys() {
        for key in ["\x1b[<64;4;8M", "\x1b[<0;4;8M\x1b[<0;4;8m"] {
            assert!(pointer_keys(&[(true, key.into())]));
        }
        for key in [
            "Up", "Down", "Left", "Right", "PageUp", "PageDown", "PPage", "NPage", "Home", "End",
        ] {
            assert!(pointer_keys(&[(false, key.into())]), "{key}");
            assert!(!pointer_keys(&[(true, key.into())]), "literal {key}");
            for modifier in ["S-", "M-", "C-"] {
                assert!(!pointer_keys(&[(false, format!("{modifier}{key}"))]));
            }
            assert!(!pointer_keys(&[(false, key.into()), (true, "text".into())]));
        }
        for key in [
            "",
            "text",
            "\x1b[<0;4;8Mtext",
            "\x1b[<0;4;8M\r",
            "\x1b[<0;x;8M",
            "\x1b[<0;4;8;2M",
        ] {
            assert!(!pointer_keys(&[(true, key.into())]));
        }
        assert!(!pointer_keys(&[(false, "Enter".into())]));
        assert!(!pointer_keys(&[]));
    }
}
