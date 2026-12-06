//! One writer per native conversation, and the one door every start of a harness goes through.
//!
//! `admit` is that door, on both runtimes and for every way a harness comes to life: Herdr add,
//! restore, restart and task open, the tmux start, and the headless runner (task start, task
//! follow and a queued follow). It derives the conversation the start resumes, from the explicit
//! conversation or from a resume or session selector in the argv, takes the conversation's claim,
//! and refuses when a live holder on Herdr, on tmux or any process already has it. Admission
//! follows one policy:
//!
//! | Start or observed pane | Herdr observation | Identification wait |
//! | --- | --- | --- |
//! | Fresh tmux start | one name-collision read, at most 2 s | none |
//! | Fresh Herdr/headless start | none | none |
//! | tmux resume, no open PCTL Herdr sessions | same bounded name read | none |
//! | tmux resume on a mixed host | same bounded name read, reused for conversation | none; a matching pending resume refuses |
//! | Herdr/headless resume, matching native resume record or argv | live holder check | up to 20 s |
//! | Plain unidentified person harness | ignored | none |
//! | Identified live holder | refused | none |
//!
//! Only then may the caller create or spawn anything: `launch::start`, the only Herdr create, and
//! `access::command`, the only headless spawn, take the `Admitted` it returns, and the tmux start
//! runs the argv it carries.
//!
//! The claim is an exclusive `flock` on `<PCTL state>/conversations/<sha256>.lock`, the folder
//! beside the tmux registry. The kernel drops it when the holder exits, crashed or not, so a stale
//! file never blocks a conversation. It only orders starters; the holder check under it is what
//! refuses. Taking it again on the same thread is free (an add that starts). A waiting starter
//! gives up after `LOCK_WAIT` and names the holder.
use anyhow::{Context, Result, bail, ensure};
use fs2::FileExt;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashSet},
    fs::File,
    io::{Read, Seek, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::{Duration, Instant},
};

/// How long a starter waits on a session name or conversation lock before it gives up.
pub const LOCK_WAIT: Duration = Duration::from_secs(180);

/// Takes the exclusive lock on `file`, waiting at most `bound`; the holder writes who it is into
/// the file, so a waiter that gives up can name it.
pub fn lock_bounded(file: &mut File, what: &str, bound: Duration) -> Result<()> {
    let started = Instant::now();
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => break,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if started.elapsed() >= bound {
                    let mut holder = String::new();
                    file.rewind().ok();
                    file.read_to_string(&mut holder).ok();
                    let holder = holder.trim();
                    bail!(
                        "{what} is held by {} for over {}s; ask again when it is done",
                        if holder.is_empty() {
                            "another pctl"
                        } else {
                            holder
                        },
                        bound.as_secs()
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e).with_context(|| what.to_owned()),
        }
    }
    stamp(file)
}

/// Writes who holds the lock into its file, for a waiter that gives up.
fn stamp(file: &mut File) -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).take(4).collect();
    file.set_len(0)?;
    write!(
        file,
        "pctl pid {} ({})",
        std::process::id(),
        args.join(" ").chars().take(80).collect::<String>()
    )?;
    Ok(())
}

thread_local! {
    static HELD: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

pub struct Claim {
    conversation: Option<String>,
    _file: Option<File>,
}

impl Drop for Claim {
    fn drop(&mut self) {
        if let Some(c) = &self.conversation {
            HELD.with_borrow_mut(|held| held.remove(c));
        }
    }
}

/// Takes the claim on `conversation` under `state`. `wait` waits, at most `LOCK_WAIT`, until a
/// running start ends; otherwise a busy claim is refused with "conversation is being started".
fn take(state: &Path, conversation: &str, wait: bool) -> Result<Claim> {
    if HELD.with_borrow(|held| held.contains(conversation)) {
        return Ok(Claim {
            conversation: None,
            _file: None,
        });
    }
    let folder = state.join("conversations");
    super::storage::private_dir(&folder)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(folder.join(format!(
            "{:x}.lock",
            Sha256::digest(conversation.as_bytes())
        )))
        .context("conversation claim")?;
    if wait {
        lock_bounded(
            &mut file,
            &format!("conversation {conversation}"),
            LOCK_WAIT,
        )?;
    } else if let Err(e) = file.try_lock_exclusive() {
        anyhow::ensure!(
            e.kind() != std::io::ErrorKind::WouldBlock,
            "conversation {conversation} is being started by another launcher; ask again when it is done"
        );
        return Err(e).context("conversation claim");
    } else {
        stamp(&mut file)?;
    }
    HELD.with_borrow_mut(|held| held.insert(conversation.to_owned()));
    Ok(Claim {
        conversation: Some(conversation.to_owned()),
        _file: Some(file),
    })
}

/// The runtime a start is on. The one rule that differs between them is a start whose
/// conversation nobody can know (see `UNKNOWABLE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Runtime {
    Herdr,
    Tmux,
    /// A headless task run: PCTL builds its argv, so a selector nobody can know never occurs.
    Headless,
}

/// What each runtime does with a selector whose conversation cannot be known before the harness
/// runs (`--continue`, a bare `--resume` picker, `codex resume --last`). Herdr refuses it: it would
/// start a writer on a conversation no check can see. tmux keeps its tested contract, a profile
/// that picks its own conversation keeps doing so, unclaimed.
const UNKNOWABLE: &[(Runtime, bool)] = &[
    (Runtime::Herdr, false),
    (Runtime::Tmux, true),
    (Runtime::Headless, false),
];

/// How a harness command line picks its conversation.
#[derive(Debug, PartialEq, Eq)]
pub enum Selects {
    /// No selector: a fresh conversation.
    New,
    /// This conversation, by id.
    Resumes(String),
    /// One the harness picks itself; the word that does it.
    Unknowable(String),
}

/// Codex options that take a value: their value is never the `resume` subcommand.
pub const CODEX_VALUED: &[&str] = &[
    "-c",
    "--config",
    "-m",
    "--model",
    "-p",
    "--profile",
    "-s",
    "--sandbox",
    "-a",
    "--ask-for-approval",
    "-C",
    "--cd",
    "-i",
    "--image",
    "--enable",
    "--disable",
    "--add-dir",
    "--local-provider",
    "--remote",
    "--remote-auth-token-env",
    "-o",
    "--output-last-message",
    "--output-schema",
    "--thread-source",
];

/// An id PCTL passes to a harness: letters, digits, `-` and `_`, not an option.
pub fn plain_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

/// The conversation `args` (the words after the harness) select for `harness`: Claude Code's
/// `--resume`/`-r`/`--session-id ID` and `-c`/`--continue`, OpenCode's `--session`/`-s ID` and
/// `-c`/`--continue`, Codex's `resume ID` and `resume --last`. Other harnesses: `New`.
pub fn selects(harness: &str, args: &[String]) -> Selects {
    let (valued, picker, bare): (&[&str], &[&str], &[&str]) = match harness {
        "claude" => (
            &["--session-id"],
            &["--resume", "-r"],
            &["--continue", "-c"],
        ),
        "opencode" => (&["--session", "-s"], &[], &["--continue", "-c"]),
        "codex" => {
            let at = args.iter().enumerate().position(|(i, word)| {
                word == "resume" && (i == 0 || !CODEX_VALUED.contains(&args[i - 1].as_str()))
            });
            return match at.map(|i| args.get(i + 1)) {
                None => Selects::New,
                Some(Some(id)) if plain_id(id) => Selects::Resumes(id.clone()),
                Some(next) => {
                    Selects::Unknowable(format!("resume {}", next.map_or("", String::as_str)))
                }
            };
        }
        _ => return Selects::New,
    };
    for (i, word) in args.iter().enumerate() {
        let (flag, inline) = match word.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (word.as_str(), None),
        };
        if bare.contains(&flag) {
            return Selects::Unknowable(word.clone());
        }
        if valued.contains(&flag) || picker.contains(&flag) {
            return match inline.or(args.get(i + 1).map(String::as_str)) {
                Some(id) if plain_id(id) => Selects::Resumes(id.to_owned()),
                _ => Selects::Unknowable(word.clone()),
            };
        }
    }
    Selects::New
}

/// The conversation a start of `harness` with `args` and `explicit` (`--conversation`) runs on:
/// `None` for a fresh one, or on tmux for a profile that picks its own. Refused when the explicit
/// one and the argv's disagree, or on Herdr when the argv picks one nobody can know.
pub fn conversation(
    runtime: Runtime,
    harness: &str,
    args: &[String],
    explicit: Option<&str>,
) -> Result<Option<String>> {
    match (explicit, selects(harness, args)) {
        (Some(c), Selects::Resumes(other)) if other != c => {
            bail!("the command resumes conversation {other} but the start is for {c}")
        }
        (Some(c), _) => Ok(Some(c.to_owned())),
        (None, Selects::Resumes(c)) => Ok(Some(c)),
        (None, Selects::New) => Ok(None),
        (None, Selects::Unknowable(word)) => {
            if UNKNOWABLE.contains(&(runtime, true)) {
                return Ok(None);
            }
            bail!(
                "`{word}` picks a conversation that cannot be known before {harness} runs, so no check can keep a second writer off it; pass --conversation ID with the id to resume, or leave the selector out for a new conversation"
            )
        }
    }
}

/// `admit` refused: a live holder has the conversation (named in the message).
#[derive(Debug)]
pub struct Held(pub String);
impl std::fmt::Display for Held {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Held {}

/// A start that passed `admit`: its argv, its conversation and, until dropped, the claim on it.
pub struct Admitted {
    argv: Vec<String>,
    conversation: Option<String>,
    _claim: Option<Claim>,
    herdr_notice: Option<String>,
    retiring: Option<Retiring>,
}

/// Only the verified foreground processes of the exact occupant a restart will quit.
struct Retiring {
    pane: String,
    terminal: String,
    pids: HashSet<u32>,
}

impl Admitted {
    /// Herdr clears a native quit in memory before its debounced session save drops the resume
    /// record. Keep the conversation claim until both the processes and that saved record go.
    pub(super) fn wait_retired(
        &self,
        client: &super::Client,
        server: &super::client::Server,
    ) -> Result<()> {
        let Some(retiring) = &self.retiring else {
            return Ok(());
        };
        let deadline = Instant::now() + IDENTIFY_WAIT;
        loop {
            let panes = client.call_at(
                server,
                "pane.list",
                serde_json::json!({}),
                Duration::from_secs(3),
            )?;
            let pane = panes["panes"]
                .as_array()
                .context("missing Herdr panes")?
                .iter()
                .find(|p| p["pane_id"] == retiring.pane);
            ensure!(
                pane.is_some_and(|p| p["terminal_id"] == retiring.terminal && p["agent"].is_null()),
                "quit pane changed occupant or terminal; inspect {}",
                retiring.pane
            );
            if retiring.pids.iter().all(|pid| !alive(*pid))
                && !resume_records(client)?.contains_key(&retiring.pane)
            {
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "native quit has not retired its processes and saved resume record; inspect {}; do not replay",
                retiring.pane
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn herdr_notice(&self) -> Option<&str> {
        self.herdr_notice.as_deref()
    }

    pub fn argv(&self) -> &[String] {
        &self.argv
    }
    pub fn conversation(&self) -> Option<&str> {
        self.conversation.as_deref()
    }
}

/// Where a start runs, with what the door needs from that runtime.
pub enum On<'a> {
    /// Herdr: the caller's server, whose agents are holders (an error reading them refuses).
    Herdr(&'a super::Client),
    /// Admit the replacement while this exact idle occupant still runs, before native quit.
    HerdrRestart {
        client: &'a super::Client,
        live: &'a Value,
    },
    /// tmux: its state folder, and the agent being started (its own registry row holds nothing).
    Tmux {
        state: &'a Path,
        agent: &'a str,
        name: &'a str,
        resuming: bool,
    },
    /// A headless run (no pane). `herdr`: the caller is on Herdr, so the Herdr server in its
    /// environment must answer; otherwise that server is asked only when one answers.
    Headless { herdr: bool },
}

/// The one door every start of a harness goes through, on either runtime. `argv` is the command
/// the start runs, `args` the range of it that are the harness's own words (after the harness and
/// any wrapper), `harness` its kind, `explicit` the conversation PCTL asked for. Derives the
/// conversation, takes its claim (on Herdr and headless waiting, bounded, for a running start), and
/// refuses with `Held` if a live holder has it: a Herdr agent, a tmux run, or a process whose argv
/// names it, or a pending native resume of this kind that could hold it and within
/// `IDENTIFY_WAIT` shows no conversation at all. Plain unidentified person harnesses are ignored. `seen` is what an earlier look learned about
/// unnamed panes (restore's own wait); it only grows. Nothing is created here.
pub fn admit(
    on: On<'_>,
    harness: &str,
    argv: Vec<String>,
    args: std::ops::Range<usize>,
    explicit: Option<&str>,
    seen: &mut Identified,
) -> Result<Admitted> {
    let replacing = match &on {
        On::HerdrRestart { live, .. } => Some(*live),
        _ => None,
    };
    let (runtime, state, herdr, strict, tmux_self, consult, tmux_name) = match on {
        On::Herdr(client) | On::HerdrRestart { client, .. } => (
            Runtime::Herdr,
            super::projects::state_path(),
            Some(Owned::Borrowed(client)),
            true,
            None,
            true,
            None,
        ),
        On::Tmux {
            state,
            agent,
            name,
            resuming,
        } => (
            Runtime::Tmux,
            state.to_owned(),
            None,
            false,
            Some(agent),
            resuming,
            Some(name),
        ),
        On::Headless { herdr } => (
            Runtime::Headless,
            super::projects::state_path(),
            herdr
                .then(super::Client::from_env)
                .transpose()?
                .map(Owned::Owned),
            herdr,
            None,
            true,
            None,
        ),
    };
    let conversation = conversation(
        runtime,
        harness,
        argv.get(args).context("harness arguments")?,
        explicit,
    )?;
    if conversation.is_none() && runtime != Runtime::Tmux {
        return Ok(Admitted {
            argv,
            conversation,
            _claim: None,
            herdr_notice: None,
            retiring: None,
        });
    }
    let claim = conversation
        .as_deref()
        .map(|c| take(&state, c, runtime != Runtime::Tmux))
        .transpose()?;
    let host_herdr = runtime == Runtime::Tmux
        && super::roster::Log::new(super::roster::path()?)
            .read()?
            .entries
            .values()
            .any(|e| e.closed.is_none());
    let herdr = herdr.or_else(|| {
        super::Client::from_env()
            .ok()
            .filter(|c| runtime == Runtime::Tmux || c.session().is_ok())
            .map(Owned::Owned)
    });
    let client = herdr.as_ref().map(Owned::get);
    let expected = host_herdr
        || client.is_some_and(|c| c.socket_present())
        || ["HERDR_SOCKET_PATH", "HERDR_SESSION", "HERDR_PANE_ID"]
            .iter()
            .any(|key| std::env::var(key).is_ok_and(|v| !v.is_empty()));
    let mut herdr_notice = None;
    let agents = match client {
        Some(client) if strict => Some(client.live_agents()?),
        _ if runtime == Runtime::Tmux && !expected => None,
        Some(client) if runtime == Runtime::Tmux => {
            match client.call("agent.list", serde_json::json!({}), Duration::from_secs(2)) {
                Ok(v) => match v["agents"].as_array() {
                    Some(agents) => Some(agents.clone()),
                    None => {
                        herdr_notice =
                            Some("Herdr side was not checked (invalid agent response)".into());
                        None
                    }
                },
                Err(e) => {
                    let not_running = e.downcast_ref::<std::io::Error>().is_some_and(|e| {
                        matches!(
                            e.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                        )
                    });
                    herdr_notice = Some(
                        if not_running {
                            "Herdr side was not checked (not running)"
                        } else {
                            "Herdr side was not checked (no answer within 2 s)"
                        }
                        .into(),
                    );
                    None
                }
            }
        }
        Some(client) => client
            .call("agent.list", serde_json::json!({}), Duration::from_secs(3))
            .ok()
            .and_then(|v| v["agents"].as_array().cloned()),
        None => {
            if runtime == Runtime::Tmux && expected {
                herdr_notice = Some("Herdr side was not checked (not running)".into());
            }
            None
        }
    };
    if let Some(name) = tmux_name
        && agents
            .as_ref()
            .is_some_and(|agents| agents.iter().any(|a| a["name"] == name))
    {
        return Err(Held("session name already live on Herdr".into()).into());
    }
    let Some(c) = conversation.as_deref() else {
        return Ok(Admitted {
            argv,
            conversation,
            _claim: claim,
            herdr_notice,
            retiring: None,
        });
    };
    let retiring = replacing
        .map(|live| -> Result<Retiring> {
            let client = client.context("restart requires Herdr")?;
            ensure!(
                agents
                    .as_ref()
                    .is_some_and(|agents| agents.iter().any(|a| super::same_occupant(live, a))),
                "occupant changed before restart admission"
            );
            ensure!(
                identify(client, herdr_kind(harness), live, c).is_some_and(|(ours, _)| ours),
                "restart occupant has not verified conversation {c}"
            );
            let pane = super::field(live, "pane_id")?;
            let info = client.rpc("pane.process_info", serde_json::json!({"pane_id":pane}))?;
            let info = &info["process_info"];
            let pids: HashSet<u32> = info["foreground_processes"]
                .as_array()
                .context("missing foreground processes")?
                .iter()
                .filter(|p| p["pid"] != info["shell_pid"])
                .filter_map(|p| p["pid"].as_u64().and_then(|p| u32::try_from(p).ok()))
                .collect();
            ensure!(
                !pids.is_empty(),
                "restart occupant has no verified foreground process"
            );
            Ok(Retiring {
                pane: pane.into(),
                terminal: super::field(live, "terminal_id")?.into(),
                pids,
            })
        })
        .transpose()?;
    let other_agents = agents.as_ref().map(|agents| {
        agents
            .iter()
            .filter(|a| {
                retiring
                    .as_ref()
                    .is_none_or(|r| a["pane_id"] != r.pane || a["terminal_id"] != r.terminal)
            })
            .cloned()
            .collect::<Vec<_>>()
    });
    if let Some(holder) = holder(
        c,
        other_agents.as_deref(),
        tmux_self,
        retiring.as_ref().map(|r| &r.pids),
    )? {
        return Err(Held(format!(
            "conversation {c} is already held by {holder}; stop that one first"
        ))
        .into());
    }
    if let Some(client) = client.filter(|_| agents.is_some()) {
        let kind = herdr_kind(harness);
        if runtime == Runtime::Tmux {
            if !consult || !host_herdr {
                return Ok(Admitted {
                    argv,
                    conversation,
                    _claim: claim,
                    herdr_notice,
                    retiring: None,
                });
            }
            // Reuse the bounded name observation. Matching pending resumes refuse immediately;
            // tmux never starts an identification loop.
            let records = match resume_records(client) {
                Ok(records) => records,
                Err(e) => {
                    herdr_notice = Some(format!("Herdr side was not checked ({e:#})"));
                    return Ok(Admitted {
                        argv,
                        conversation,
                        _claim: claim,
                        herdr_notice,
                        retiring: None,
                    });
                }
            };
            if let Some(agent) = agents.as_ref().into_iter().flatten().find(|a| {
                a["agent"] == kind
                    && a["pane_id"].as_str().is_some_and(|p| {
                        records.get(p).is_some_and(|(k, id)| {
                            k == kind && id.as_deref().is_none_or(|id| id == c)
                        })
                    })
            }) {
                return Err(Held(format!("conversation {c} may be held by Herdr's pending {kind} resume in pane {}; ask again when it identifies", agent["pane_id"].as_str().unwrap_or("?"))).into());
            }
            return Ok(Admitted {
                argv,
                conversation,
                _claim: claim,
                herdr_notice,
                retiring: None,
            });
        }
        let found = unnamed(
            client,
            kind,
            c,
            Scope::Everywhere,
            seen.deadline
                .unwrap_or_else(|| Instant::now() + IDENTIFY_WAIT),
            seen,
        )?;
        if !found.recorded.is_empty() {
            return Err(Held(recorded_reason(&found.recorded)).into());
        }
        if let Some(agent) = found.ours.first() {
            return Err(Held(format!(
                "conversation {c} is already held by an unnamed {kind} in pane {} (Herdr's own resume of it); stop that one first",
                agent["pane_id"].as_str().unwrap_or("?")
            ))
            .into());
        }
        if !found.unknown.is_empty() {
            return Err(Held(format!(
                "{kind} runs unnamed in {} {} and within {}s showed no conversation (no report, no rollout file, no id on its command line), so it may be Herdr's own resume of conversation {c}; nothing starts beside a harness that cannot be identified: quit it or wait for it to show its conversation, then ask again",
                if found.unknown.len() == 1 { "pane" } else { "panes" },
                found.unknown.join(", "),
                IDENTIFY_WAIT.as_secs()
            ))
            .into());
        }
    }
    Ok(Admitted {
        argv,
        conversation,
        _claim: claim,
        herdr_notice,
        retiring,
    })
}

enum Owned<'a> {
    Borrowed(&'a super::Client),
    Owned(super::Client),
}
impl Owned<'_> {
    fn get(&self) -> &super::Client {
        match self {
            Owned::Borrowed(client) => client,
            Owned::Owned(client) => client,
        }
    }
}

/// The kind Herdr lists a harness under (`claude-on` runs Claude Code).
fn herdr_kind(harness: &str) -> &str {
    match harness {
        "claude-on" => "claude",
        other => other,
    }
}

/// A live holder of `conversation`: a Herdr agent on `herdr` whose native report is it (`strict`:
/// an error reading the agents refuses; otherwise it counts as no agents), a tmux session with a
/// run on it other than `tmux_self`, or a process whose argv names it.
fn holder(
    conversation: &str,
    agents: Option<&[Value]>,
    tmux_self: Option<&str>,
    retiring: Option<&HashSet<u32>>,
) -> Result<Option<String>> {
    // A row without a harness is a shell under Herdr's stale record of the session, no writer; a
    // harness Herdr does not see is found by its argv below.
    if let Some(agent) = agents
        .into_iter()
        .flatten()
        .find(|a| !a["agent"].is_null() && super::conversation(a) == Some(conversation))
    {
        return Ok(Some(format!(
            "Herdr agent {} in pane {}",
            agent["name"].as_str().unwrap_or("(unnamed)"),
            agent["pane_id"].as_str().unwrap_or("?")
        )));
    }
    let registry = super::projects::registry()?;
    let running = |id: &Value| {
        registry["runs"]
            .as_array()
            .is_some_and(|runs| runs.iter().any(|r| r["agent_id"] == *id))
    };
    if let Some(agent) = registry["agents"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|a| {
            a["conversation"] == conversation
                && running(&a["id"])
                && tmux_self.is_none_or(|own| a["id"] != own)
        })
    {
        return Ok(Some(format!(
            "tmux session {}",
            agent["name"].as_str().unwrap_or("?")
        )));
    }
    argv_holder_except(conversation, retiring)
}

/// How long a start waits for pending native resumes of its kind to show which conversation
/// it runs. Herdr lists its native resumes at once but starts them one at a time (100 ms apart by
/// default) in a shell that must start first; real Codex holds its rollout file about 1.3 s after
/// its process starts.
pub const IDENTIFY_WAIT: Duration = Duration::from_secs(20);

/// What a door has learned about one unnamed harness pane.
struct Seen {
    agent: Value,
    /// Some(true): runs the conversation; Some(false): another one; None: not yet known.
    ours: Option<bool>,
    /// The process that showed it, alive while the finding holds.
    pid: Option<u32>,
    resuming: bool,
}

/// What the doors have learned about unnamed harness panes, by pane; see `unnamed`.
#[derive(Default)]
pub struct Identified {
    panes: BTreeMap<String, Seen>,
    pub deadline: Option<Instant>,
}
impl Identified {
    pub fn until(deadline: Instant) -> Self {
        Self {
            deadline: Some(deadline),
            ..Self::default()
        }
    }
}

/// The unnamed harnesses of one kind that `unnamed` looked at.
#[derive(Default)]
pub struct Unnamed {
    /// Identified as running the conversation.
    pub ours: Vec<Value>,
    /// Panes whose harness showed no conversation at all.
    pub unknown: Vec<String>,
    /// A matching recorded shell without an observed pending harness; refuse without adopting.
    pub recorded: Vec<String>,
}

/// Where `unnamed` looks for new unnamed harnesses (what `seen` holds is always asked again).
#[derive(Clone, Copy)]
pub enum Scope<'a> {
    Everywhere,
    Workspace(&'a str),
    Nowhere,
}

fn exhausted(
    records: &BTreeMap<String, (String, Option<String>)>,
    seen: &BTreeMap<String, Seen>,
    native: bool,
    kind: &str,
    conversation: &str,
    scope: Scope<'_>,
) -> Unnamed {
    let mut found = Unnamed::default();
    for (pane, s) in seen {
        if s.agent["agent"] != kind {
            continue;
        }
        match s.ours {
            Some(true) => found.ours.push(s.agent.clone()),
            None if s.resuming => found.unknown.push(pane.clone()),
            _ => {}
        }
    }
    if native {
        for (pane, (k, id)) in records {
            if k == kind
                && id.as_deref().is_none_or(|id| id == conversation)
                && !seen.contains_key(pane)
                && match scope {
                    Scope::Everywhere => true,
                    Scope::Workspace(w) => pane
                        .split_once(':')
                        .is_some_and(|(workspace, _)| workspace == w),
                    Scope::Nowhere => false,
                }
            {
                found.recorded.push(pane.clone());
            }
        }
    }
    found
}

/// The unnamed harnesses of `kind` in `scope` on `client`'s server, each identified as running
/// `conversation`, another one, or nothing yet. Waits until none is unidentified or `deadline`
/// passes.
///
/// `seen` is what earlier calls learned, and it only grows: a pane once listed stays in it, even
/// while Herdr lists no harness in it (its listing may lapse), until the pane goes, its terminal
/// changes or another name takes it. A finding stays while the process that showed it lives; then
/// the pane is asked again.
pub fn unnamed(
    client: &super::Client,
    kind: &str,
    conversation: &str,
    scope: Scope<'_>,
    deadline: Instant,
    seen: &mut Identified,
) -> Result<Unnamed> {
    let client = client.until(deadline);
    let client = &client;
    let seen = &mut seen.panes;
    loop {
        let records = resume_records(client)?;
        let native = super::launch::native_resume(client);
        let expired = || exhausted(&records, seen, native, kind, conversation, scope);
        if Instant::now() >= deadline {
            return Ok(expired());
        }
        let agents = match client.rpc("agent.list", serde_json::json!({})) {
            Ok(agents) => agents,
            Err(_) if Instant::now() >= deadline => return Ok(expired()),
            Err(e) => return Err(e),
        };
        let agents = agents["agents"]
            .as_array()
            .context("missing Herdr agents")?;
        let mut listed: Vec<Value> = agents
            .iter()
            .filter(|a| {
                a["name"].as_str().is_none_or(str::is_empty)
                    && a["agent"] == kind
                    && match scope {
                        Scope::Everywhere => true,
                        Scope::Workspace(w) => a["workspace_id"] == w,
                        Scope::Nowhere => false,
                    }
            })
            .cloned()
            .collect();
        let pending_records = native
            && records
                .values()
                .any(|(k, id)| k == kind && id.as_deref().is_none_or(|id| id == conversation));
        // Nothing unnamed of this kind, now or before: nothing to identify.
        if listed.is_empty() && seen.is_empty() && !pending_records {
            return Ok(Unnamed::default());
        }
        let panes = match client.rpc("pane.list", serde_json::json!({})) {
            Ok(panes) => panes,
            Err(_) if Instant::now() >= deadline => return Ok(expired()),
            Err(e) => return Err(e),
        };
        let panes = panes["panes"].as_array().context("missing Herdr panes")?;
        let mut recorded = Vec::new();
        if pending_records {
            for p in panes {
                let Some(pane) = p["pane_id"].as_str() else {
                    continue;
                };
                if !records.get(pane).is_some_and(|(k, id)| {
                    k == kind && id.as_deref().is_none_or(|id| id == conversation)
                }) || listed.iter().any(|a| a["pane_id"] == pane)
                    || agents.iter().any(|a| {
                        a["pane_id"] == pane && !a["name"].as_str().is_none_or(str::is_empty)
                    })
                    || !(p["agent"].is_null() || p["agent"] == kind)
                    || !match scope {
                        Scope::Everywhere => true,
                        Scope::Workspace(w) => p["workspace_id"] == w,
                        Scope::Nowhere => false,
                    }
                {
                    continue;
                }
                if p["agent"].is_null() && !seen.contains_key(pane) {
                    recorded.push(pane.to_owned());
                    continue;
                }
                let mut row = p.clone();
                if p["agent"].is_null() {
                    row["agent_session"] = Value::Null;
                }
                row["agent"] = serde_json::json!(kind);
                listed.push(row);
            }
        }
        for agent in &listed {
            let pane = super::field(agent, "pane_id")?.to_owned();
            let marked = records.get(&pane).is_some_and(|(k, id)| {
                k == kind && id.as_deref().is_none_or(|id| id == conversation)
            });
            let initial = if seen.contains_key(&pane) {
                None
            } else {
                identify(client, kind, agent, conversation)
            };
            if !seen.contains_key(&pane) && initial.is_none() && !marked {
                continue;
            }
            match seen.get_mut(&pane) {
                // The latest row (a report since), with what was learned.
                Some(s) if s.agent["terminal_id"] == agent["terminal_id"] => {
                    s.agent = agent.clone();
                    s.resuming = marked;
                }
                _ => {
                    seen.insert(
                        pane,
                        Seen {
                            agent: agent.clone(),
                            ours: initial.map(|(ours, _)| ours),
                            pid: initial.and_then(|(_, pid)| pid),
                            resuming: marked,
                        },
                    );
                }
            }
        }
        seen.retain(|pane, s| {
            let named = agents.iter().any(|a| {
                a["pane_id"] == pane.as_str() && !a["name"].as_str().is_none_or(str::is_empty)
            });
            !named
                && panes.iter().any(|p| {
                    p["pane_id"] == pane.as_str() && p["terminal_id"] == s.agent["terminal_id"]
                })
        });
        let mut found = Unnamed {
            recorded,
            ..Unnamed::default()
        };
        for (pane, s) in seen.iter_mut() {
            if s.agent["agent"] != kind {
                continue;
            }
            if s.pid.is_some_and(|pid| !alive(pid)) {
                s.ours = None;
                s.pid = None;
            }
            if s.ours.is_none()
                && let Some((ours, pid)) = identify(client, kind, &s.agent, conversation)
            {
                s.ours = Some(ours);
                s.pid = pid;
            }
            match s.ours {
                Some(true) => found.ours.push(s.agent.clone()),
                Some(false) => {}
                None if s.resuming => found.unknown.push(pane.clone()),
                None => {}
            }
        }
        if !found.recorded.is_empty() || found.unknown.is_empty() || Instant::now() >= deadline {
            return Ok(found);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Public pane numbers map Herdr's saved internal pane ids to the ids in agent.list.
/// Only Herdr's own resume records qualify; a runtime harness row alone is not a pending resume.
#[derive(Debug)]
pub(super) struct RecordsUnavailable(String);
impl std::fmt::Display for RecordsUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for RecordsUnavailable {}

pub fn recorded_reason(panes: &[String]) -> String {
    format!(
        "Herdr records this conversation in pane(s) {} without a verified running harness; close the recorded pane before restoring: {}",
        panes.join(", "),
        panes
            .iter()
            .map(|p| format!("`{}`", super::restore::close_command(p)))
            .collect::<Vec<_>>()
            .join("; ")
    )
}
fn resume_records(client: &super::Client) -> Result<BTreeMap<String, (String, Option<String>)>> {
    let saved = client
        .resume_records()
        .map_err(|e| RecordsUnavailable(format!("unreadable Herdr resume records: {e:#}")))?;
    if !saved.is_null() && saved["version"] != 3 {
        return Err(RecordsUnavailable(format!(
            "unsupported Herdr resume-record version {}; expected 3",
            saved
                .get("version")
                .map(Value::to_string)
                .unwrap_or_else(|| "missing".into())
        ))
        .into());
    }
    Ok(saved_resumes(&saved))
}
fn saved_resumes(saved: &Value) -> BTreeMap<String, (String, Option<String>)> {
    let mut records = BTreeMap::new();
    for w in saved["workspaces"].as_array().into_iter().flatten() {
        let Some(workspace) = w["id"].as_str() else {
            continue;
        };
        for tab in w["tabs"].as_array().into_iter().flatten() {
            for (id, pane) in tab["panes"].as_object().into_iter().flatten() {
                let record = &pane["agent_resume"];
                let Some(kind) = record["agent"].as_str() else {
                    continue;
                };
                let Some(number) = w["public_pane_numbers"][id].as_u64() else {
                    continue;
                };
                let argv: Vec<String> =
                    serde_json::from_value(record["argv"].clone()).unwrap_or_default();
                records.insert(
                    format!("{workspace}:p{number}"),
                    (kind.to_owned(), resumed(kind, &argv)),
                );
            }
        }
    }
    records
}

/// Whether a harness runs `conversation`, and the process that shows it, by means that need no
/// turn: the id on its process's command line (Herdr's native resume runs PCTL's resume command),
/// Herdr's report or record of it, for Codex the rollout file its process holds open, or another id
/// its command line resumes. None while none of these shows (Herdr lists a resume before its
/// process runs).
pub fn identify(
    client: &super::Client,
    kind: &str,
    agent: &Value,
    conversation: &str,
) -> Option<(bool, Option<u32>)> {
    let info = agent["pane_id"].as_str().and_then(|pane| {
        client
            .rpc("pane.process_info", serde_json::json!({"pane_id":pane}))
            .ok()
    });
    let info = info.as_ref().map(|i| &i["process_info"]);
    let running: Vec<(Option<u32>, Vec<String>)> = info
        .and_then(|i| i["foreground_processes"].as_array())
        .map(|front| {
            front
                .iter()
                .filter_map(|p| {
                    let argv = serde_json::from_value::<Vec<String>>(p["argv"].clone()).ok()?;
                    Some((p["pid"].as_u64().and_then(|n| u32::try_from(n).ok()), argv))
                })
                .collect()
        })
        .unwrap_or_default();
    let names = |word: &str| {
        word == conversation
            || word
                .rsplit_once('=')
                .is_some_and(|(_, value)| value == conversation)
    };
    if let Some((pid, _)) = running
        .iter()
        .find(|(_, argv)| argv.iter().any(|word| names(word)))
    {
        return Some((true, *pid));
    }
    // The harness in front: its own process group leads the pane's terminal.
    let front = info
        .and_then(|i| i["foreground_process_group_id"].as_u64())
        .and_then(|n| u32::try_from(n).ok());
    if let Some(found) = super::native_conversation(client, agent) {
        return Some((found == conversation, front));
    }
    running
        .iter()
        .find_map(|(pid, argv)| resumed(kind, argv).map(|found| (found == conversation, *pid)))
}

/// The conversation a harness command line resumes, when it names one (`selects`).
pub fn resumed(kind: &str, argv: &[String]) -> Option<String> {
    match selects(kind, argv.get(1..).unwrap_or_default()) {
        Selects::Resumes(c) => Some(c),
        _ => None,
    }
}

/// Whether process `pid` exists (one of another user counts).
fn alive(pid: u32) -> bool {
    libc::pid_t::try_from(pid).is_ok_and(|pid| {
        // SAFETY: signal 0 only checks that the process exists; nothing is sent.
        pid > 0
            && (unsafe { libc::kill(pid, 0) } == 0
                || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
    })
}

/// A process, other than this pctl and its ancestors, whose argv names `conversation`.
pub fn argv_holder(conversation: &str) -> Result<Option<String>> {
    argv_holder_except(conversation, None)
}
fn argv_holder_except(
    conversation: &str,
    retiring: Option<&HashSet<u32>>,
) -> Result<Option<String>> {
    let ps = mdv::process::command("/bin/ps")
        .args(["-axww", "-o", "pid=,ppid=,command="])
        .output()
        .context("ps")?;
    anyhow::ensure!(ps.status.success(), "ps failed");
    let ps = String::from_utf8_lossy(&ps.stdout);
    let rows: Vec<(u32, u32, &str)> = ps
        .lines()
        .filter_map(|line| {
            let mut words = line.trim_start().splitn(2, ' ');
            let pid = words.next()?.parse().ok()?;
            let rest = words.next()?.trim_start();
            let (ppid, command) = rest.split_once(' ').unwrap_or((rest, ""));
            Some((pid, ppid.parse().ok()?, command))
        })
        .collect();
    // This pctl and the commands that started it name the conversation too; they hold nothing.
    let mut own = std::collections::BTreeSet::from([std::process::id()]);
    let mut at = std::process::id();
    while let Some((_, parent, _)) = rows.iter().find(|(pid, _, _)| *pid == at) {
        if *parent <= 1 || !own.insert(*parent) {
            break;
        }
        at = *parent;
    }
    Ok(rows.iter().find_map(|(pid, _, command)| {
        (!own.contains(pid)
            && !retiring.is_some_and(|pids| pids.contains(pid))
            && command.split_whitespace().any(|word| {
                word == conversation
                    || word
                        .rsplit_once('=')
                        .is_some_and(|(_, value)| value == conversation)
            }))
        .then(|| {
            format!(
                "process {pid} ({})",
                command.chars().take(80).collect::<String>()
            )
        })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }
    #[test]
    fn a_start_runs_on_the_conversation_its_argv_or_option_names() {
        let on = |runtime, line: &str, explicit| {
            let argv = words(line);
            conversation(runtime, &argv[0], &argv[1..], explicit).map_err(|e| format!("{e:#}"))
        };
        use Runtime::{Herdr, Tmux};
        assert_eq!(
            on(Herdr, "claude --resume abc", None),
            Ok(Some("abc".into()))
        );
        assert_eq!(
            on(Herdr, "claude --model m -r=abc", None),
            Ok(Some("abc".into()))
        );
        assert_eq!(
            on(Herdr, "claude --session-id abc", None),
            Ok(Some("abc".into()))
        );
        assert_eq!(
            on(Herdr, "opencode -s ses_1", None),
            Ok(Some("ses_1".into()))
        );
        assert_eq!(
            on(Herdr, "codex -c a=b -m resume resume 01a-1", None),
            Ok(Some("01a-1".into())),
            "an option's value is never the subcommand"
        );
        assert_eq!(on(Herdr, "claude --model m", None), Ok(None));
        assert_eq!(on(Herdr, "claude", Some("abc")), Ok(Some("abc".into())));
        assert_eq!(
            on(Herdr, "claude --resume abc", Some("abc")),
            Ok(Some("abc".into()))
        );
        assert!(
            on(Herdr, "claude --resume xyz", Some("abc"))
                .is_err_and(|e| e.contains("resumes conversation xyz"))
        );
        for picks in [
            "claude --continue",
            "claude -c",
            "claude --resume",
            "claude -r --model m",
            "opencode --continue",
            "codex resume --last",
            "codex resume",
        ] {
            assert!(
                on(Herdr, picks, None).is_err_and(|e| e.contains("cannot be known")),
                "{picks}"
            );
            assert_eq!(
                on(Tmux, picks, None),
                Ok(None),
                "tmux keeps a profile that picks its own: {picks}"
            );
            assert_eq!(
                on(Herdr, picks, Some("abc")),
                Ok(Some("abc".into())),
                "{picks}"
            );
        }
        assert_eq!(
            on(Herdr, "kimi --continue", None),
            Ok(None),
            "no table for this harness"
        );
    }

    /// A place in production source that creates a pane, tab, workspace or tmux window, or that
    /// spawns a program the source does not name literally (it could be a harness).
    #[derive(Debug, Clone, PartialEq)]
    struct Site {
        file: String,
        function: String,
        what: String,
    }

    /// Requests that make a place a harness can run in, or start one (Herdr `agent.start`).
    const CREATES: &[&str] = &[
        "\"tab.create\"",
        "\"pane.split\"",
        "\"workspace.create\"",
        "\"agent.start\"",
        "\"new-window",
        "\"new-session",
        "\"split-window",
        "\"respawn-pane",
        "\"respawn-window",
    ];
    /// The ways production code builds a process.
    /// (Spelled in parts: the source guards in tests/ read this file too.)
    const SPAWNS: &[&str] = &[
        "process::command(",
        concat!("Command", "::new("),
        "child_command(",
    ];
    /// Harness programs: a literal spawn of one is never allowed.
    const HARNESSES: &[&str] = &["claude", "claude-on", "codex", "opencode", "kimi"];

    /// Every create and every non-literal spawn in `text`. Test code (an item under `#[cfg(test)]`,
    /// to its closing brace at the attribute's indentation, as rustfmt lays it out) and comments
    /// are skipped; production code after a test module is scanned.
    fn sites(file: &str, text: &str) -> Vec<Site> {
        let mut found = Vec::new();
        let mut function = String::new();
        let mut test: Option<String> = None;
        let mut attribute = false;
        for line in text.lines() {
            let trimmed = line.trim_start();
            let indent = &line[..line.len() - trimmed.len()];
            if let Some(end) = &test {
                if line == end {
                    test = None;
                }
                continue;
            }
            if attribute {
                attribute = false;
                if !trimmed.ends_with(';') {
                    test = Some(format!("{indent}}}"));
                }
                continue;
            }
            if trimmed.starts_with("#[cfg(test)]") || trimmed.starts_with("#[cfg(all(test") {
                attribute = true;
                continue;
            }
            if trimmed.starts_with("//") {
                continue;
            }
            if let Some(at) = line.find("fn ") {
                let name: String = line[at + 3..]
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                if !name.is_empty()
                    && line[..at].split_whitespace().all(|w| {
                        matches!(
                            w,
                            "pub" | "pub(crate)" | "pub(super)" | "async" | "unsafe" | "const"
                        )
                    })
                {
                    function = name;
                }
            }
            let mut site = |what: String| {
                found.push(Site {
                    file: file.to_owned(),
                    function: function.clone(),
                    what,
                })
            };
            for create in CREATES.iter().filter(|c| line.contains(*c)) {
                site(format!("creates {create}"));
            }
            for spawn in SPAWNS {
                for (at, _) in line.match_indices(spawn) {
                    if line[..at].ends_with("fn ") {
                        continue;
                    }
                    let argument = line[at + spawn.len()..].trim_start();
                    if let Some(literal) = argument.strip_prefix('"') {
                        let program = literal.split('"').next().unwrap_or_default();
                        let base = program.rsplit('/').next().unwrap_or_default();
                        if HARNESSES.contains(&base) {
                            site(format!("spawns the harness {program}"));
                        }
                    } else if !argument.starts_with("std::env::current_exe()") {
                        site(format!(
                            "spawns {}",
                            argument.chars().take(40).collect::<String>()
                        ));
                    }
                }
            }
        }
        found
    }

    /// Every production create and non-literal spawn under `src/`.
    fn all_sites(root: &Path) -> Vec<Site> {
        let mut files = vec![root.join("src")];
        let mut found = Vec::new();
        while let Some(path) = files.pop() {
            if path.is_dir() {
                files.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
                continue;
            }
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let relative = path.strip_prefix(root).unwrap().to_string_lossy();
            found.extend(sites(&relative, &std::fs::read_to_string(&path).unwrap()));
        }
        found
    }

    /// The doors: the only functions that may create a place a harness runs in, or spawn a program
    /// the source does not name literally. (file, function, why it may)
    const DOORS: &[(&str, &str, &str)] = &[
        (
            "src/poh/launch.rs",
            "start",
            "the only Herdr create; takes Admitted",
        ),
        (
            "src/poh/access.rs",
            "command",
            "the only headless spawn; takes Admitted (the runner calls admit)",
        ),
        (
            "src/lib.rs",
            "start_locked",
            "the tmux start; calls claim::admit and runs the admitted argv",
        ),
        (
            "src/poh/launch/shell.rs",
            "harness",
            "inside the pane launch::start created: the argv its admitted ticket names",
        ),
        (
            "src/backend/tmux.rs",
            "input_session",
            "PCTL's input guard window, no harness",
        ),
        (
            "src/poh/launch/shell.rs",
            "resolve",
            "pctl itself (the resolver path), to redeem the ticket",
        ),
        (
            "src/poh/launch/shell.rs",
            "run",
            "the person's own shell, after the harness or instead of it",
        ),
        (
            "src/session.rs",
            "opencode_name_api",
            "OpenCode's `api` subcommand: reads or titles a session, sends no prompt",
        ),
        (
            "src/session.rs",
            "linux_file_birth",
            "/usr/bin/stat or /bin/stat from a literal list",
        ),
        (
            "src/server_start.rs",
            "prepare_server",
            "the PCTL server's carrier command from its config",
        ),
        (
            "src/update.rs",
            "installed",
            "`<program> --version`: reads a version only",
        ),
        (
            "src/web.rs",
            "run",
            "re-executes pctl itself after its binary changed",
        ),
        (
            "src/app.rs",
            "start_again",
            "re-executes pctl itself after its binary changed",
        ),
        (
            "src/main.rs",
            "host_auto",
            "pctl itself (current_exe) for the chosen host",
        ),
        ("src/main.rs", "remote", "ssh to another host's pctl"),
        ("src/machine.rs", "is_self", "ssh to a host"),
        ("src/tell.rs", "remote", "ssh to another host's pctl"),
        (
            "src/tell.rs",
            "under_launchd_jobs",
            "ps or launchctl, literal",
        ),
        ("src/tellq.rs", "notify_sender", "ssh to the sender's host"),
        (
            "src/tellq.rs",
            "tell_main_stalled",
            "pctl itself (current_exe)",
        ),
        ("src/bridge.rs", "spawn_with", "ssh to another host's pctl"),
        ("src/backend/tmux.rs", "tmux_cmd", "the tmux binary"),
        ("src/backend/tmux.rs", "version", "the tmux binary, -V"),
        (
            "src/notify.rs",
            "desktop",
            "a desktop notifier from a literal list",
        ),
        (
            "src/theme.rs",
            "system_dark",
            "defaults or gsettings, literal",
        ),
        (
            "src/clipboard.rs",
            "write_text",
            "a clipboard tool from a literal list",
        ),
        (
            "src/clipboard.rs",
            "write_primary",
            "a clipboard tool from a literal list",
        ),
        (
            "src/clipboard.rs",
            "read_text",
            "a clipboard tool from a literal list",
        ),
        ("src/web/tailnet.rs", "tailscale", "the tailscale CLI"),
        (
            "src/web/docs.rs",
            "launch",
            "the system opener (open, xdg-open)",
        ),
        (
            "src/web/docs.rs",
            "launch_browser",
            "the system opener (open, xdg-open)",
        ),
        ("src/app/page.rs", "spawn", "the person's browser"),
        (
            "src/app/pdf.rs",
            "run_child",
            "pctl itself (current_exe) as the PDF renderer",
        ),
        ("src/app/pdf.rs", "desktop_open", "the system opener"),
    ];

    /// Every create of a place a harness can run in, and every spawn of a program the source does
    /// not name literally, sits in a door (`DOORS`), and the doors are `admit`'s: `launch::start`
    /// and `access::command` take an `Admitted`, the tmux start calls `admit`. A literal spawn of a
    /// harness program fails anywhere. A new create or spawn anywhere else fails here.
    #[test]
    fn every_harness_create_goes_through_admit() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let found = all_sites(root);
        let stray: Vec<&Site> = found
            .iter()
            .filter(|s| {
                !DOORS
                    .iter()
                    .any(|(f, d, _)| *f == s.file && *d == s.function)
                    || s.what.starts_with("spawns the harness")
            })
            .collect();
        assert!(
            stray.is_empty(),
            "creates or spawns outside claim::admit's doors:\n{stray:#?}"
        );
        let source = |file: &str| std::fs::read_to_string(root.join(file)).unwrap();
        assert!(source("src/poh/launch.rs").contains("admitted: &super::claim::Admitted"));
        assert!(
            source("src/poh/access.rs")
                .contains("pub fn command(admitted: &super::claim::Admitted")
        );
        let lib = source("src/lib.rs");
        let start = lib.find("fn start_locked(").unwrap();
        let body = &lib[start..start + lib[start..].find("\n    fn ").unwrap()];
        assert!(
            body.contains("poh::claim::admit("),
            "the tmux start calls admit"
        );
        let runner = source("src/poh/runner.rs");
        assert!(
            runner
                .find("super::claim::admit(")
                .zip(runner.find("super::access::command(&admitted"))
                .is_some_and(|(admit, spawn)| admit < spawn),
            "the runner admits before it spawns"
        );
        for door in DOORS {
            assert!(
                found
                    .iter()
                    .any(|s| s.file == door.0 && s.function == door.1),
                "door {door:?} no longer creates or spawns; drop it"
            );
        }
    }

    /// The scan's controls: a stray create, a stray spawn, a literal harness spawn and a production
    /// function after a test module are all found; test code and comments are not.
    #[test]
    fn the_door_scan_finds_strays() {
        let text = r#"
    fn ok() {
        let _ = "pane.list";
    }
    fn stray_create() {
        client.rpc("tab.create", json!({}));
    }
    // fn commented() { mdv::process::command(&argv[0]); }
    #[cfg(test)]
    mod tests {
        fn in_test() {
            mdv::process::command(&argv[0]);
        }
    }
    #[cfg(test)]
    use something;
    fn after_tests() {
        let mut c = std::process::RAW(&argv[0]);
    }
    fn literal() {
        WRAP::child_command("/usr/local/bin/codex").spawn();
        WRAP::child_command("/bin/ps").spawn();
    }
"#
        .replace("RAW", concat!("Command", "::new"))
        .replace("WRAP", concat!("cra", "te"));
        let found: Vec<(String, String)> = sites("x.rs", &text)
            .into_iter()
            .map(|s| (s.function, s.what))
            .collect();
        assert_eq!(
            found,
            [
                ("stray_create".into(), "creates \"tab.create\"".into()),
                ("after_tests".into(), "spawns &argv[0]);".into()),
                (
                    "literal".into(),
                    "spawns the harness /usr/local/bin/codex".into()
                ),
            ]
        );
    }
    #[test]
    fn a_second_holder_is_refused_and_a_dropped_claim_frees_it() {
        let dir = tempfile::tempdir().unwrap();
        let first = take(dir.path(), "abc", false).unwrap();
        let other = std::thread::spawn({
            let path = dir.path().to_owned();
            move || take(&path, "abc", false).map(drop)
        })
        .join()
        .unwrap();
        assert!(format!("{:#}", other.unwrap_err()).contains("being started"));
        // The same thread takes it again for free.
        drop(take(dir.path(), "abc", false).unwrap());
        drop(first);
        let path = dir.path().to_owned();
        // A waiter gives up after its bound and names the holder.
        let held = take(dir.path(), "xyz", false).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(
                dir.path()
                    .join("conversations")
                    .join(format!("{:x}.lock", Sha256::digest(b"xyz"))),
            )
            .unwrap();
        let waited = std::thread::spawn(move || {
            lock_bounded(&mut file, "conversation xyz", Duration::from_millis(200)).map(drop)
        })
        .join()
        .unwrap();
        let message = format!("{:#}", waited.unwrap_err());
        assert!(message.contains("held by pctl pid"), "{message}");
        drop(held);
        std::thread::spawn(move || take(&path, "abc", false).map(drop))
            .join()
            .unwrap()
            .unwrap();
    }
}
