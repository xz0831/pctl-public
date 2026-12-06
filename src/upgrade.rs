//! `pctl upgrade check`: what is still running on an older binary, before the binary is replaced.
//!
//! Read-only: it creates nothing in the state, starts no program and runs none of the programs it
//! finds. It lists every live headless runner (`pctl task`) of the task ledger and every other
//! long-lived pctl process of this state (`bridge`, `web`, the app, hooks, helpers, watch panes)
//! with the version of the binary *that process runs*, and says whether replacing the installed
//! binary now is safe: a process older than [`FIRST_TOLERANT`] does not know the ledger event kinds
//! later versions write and can lose its own end record.
//!
//! The version comes from the process, not from the file at the installed path (which may already
//! be replaced), and is read by looking at the image's bytes for the `X.Y.Z (commit)` text every
//! build carries (`--version` prints it), never by running the image. Linux opens the process's own
//! image (`/proc/PID/exe`). macOS cannot read a replaced image back: a binary whose file changed
//! after the process started is `unknown` and counts as older. Anything that cannot be read counts
//! as older too: a check that cannot see must not say it is safe.
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
};

/// The first version whose ledger reader tolerates event kinds it does not know.
pub const FIRST_TOLERANT: (u64, u64, u64) = (0, 13, 1);

type Version = (u64, u64, u64);

/// `X.Y.Z` and nothing else (a build suffix `-rc1` or `+meta` may follow): a word that only
/// contains three numbers is not a version.
pub fn parse_version(text: &str) -> Option<Version> {
    let word = text.split_whitespace().next()?;
    let core = word.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let (a, b, c) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let number = |s: &str| {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u64>().ok())
            .flatten()
    };
    Some((number(a)?, number(b)?, number(c)?))
}
fn show(v: Version) -> String {
    format!("{}.{}.{}", v.0, v.1, v.2)
}

/// What one process's version says about replacing the binary.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Tolerates what later versions write.
    Fine,
    /// Older than [`FIRST_TOLERANT`].
    Older,
    /// The version could not be read; treated as older (wait, or override knowingly).
    Unknown,
}
pub fn judge(version: Option<Version>) -> Verdict {
    match version {
        Some(v) if v >= FIRST_TOLERANT => Verdict::Fine,
        Some(_) => Verdict::Older,
        None => Verdict::Unknown,
    }
}

/// How a process's version was found.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
// Each platform builds some of these: Linux reads the image, macOS the file or finds it replaced.
#[allow(dead_code)]
enum Source {
    /// The process's own image was read (`/proc/PID/exe`).
    Image,
    /// The file at the process's path has not changed since the process started, so it is the image.
    UnchangedFile,
    /// The file changed after the process started and the image cannot be read back.
    Replaced,
    /// Another user's process, or no readable image.
    Unreadable,
    /// The task ledger names the runner but its identity could not be established.
    IdentityUnknown,
}
impl Source {
    fn word(self) -> &'static str {
        match self {
            Self::Image => "process_image",
            Self::UnchangedFile => "file_unchanged_since_start",
            Self::Replaced => "replaced_since_start",
            Self::Unreadable => "unreadable",
            Self::IdentityUnknown => "identity_unknown",
        }
    }
}

struct Found {
    pid: u32,
    role: &'static str,
    state: Option<PathBuf>,
    inspect_command: String,
    end_command: String,
    /// What the process is doing for the operator to wait for: a runner's task and unit, the
    /// kind of hook, the app.
    what: String,
    elapsed: Option<u64>,
    exe: Option<PathBuf>,
    version: Option<Version>,
    source: Source,
}

/// Why the check could not answer at all (as opposed to answering "wait").
#[derive(Debug)]
pub struct Failure {
    pub code: &'static str,
    pub message: String,
}
impl Failure {
    fn new(code: &'static str, e: impl std::fmt::Display) -> Self {
        Self {
            code,
            message: format!("{e:#}"),
        }
    }
}

// ---- reading an image's version without running it -------------------------------------------

/// Every `X.Y.Z (hex)` / `X.Y.Z (hex+changes)` text in the image: the form `--version` prints.
fn scan_versions(reader: &mut impl Read) -> std::io::Result<Vec<Version>> {
    let mut found: Vec<Version> = vec![];
    let mut buf = vec![0u8; 1 << 20];
    let mut keep = 0usize;
    loop {
        let n = reader.read(&mut buf[keep..])?;
        if n == 0 {
            break;
        }
        let end = keep + n;
        let data = &buf[..end];
        let mut at = 0;
        while let Some(p) = data[at..].windows(2).position(|w| w == b" (") {
            let open = at + p;
            at = open + 2;
            // Backwards: digits and dots; forwards: 7 to 40 hex digits, an optional "+changes".
            let start = data[..open]
                .iter()
                .rposition(|b| !(b.is_ascii_digit() || *b == b'.'))
                .map_or(0, |i| i + 1);
            let word = &data[start..open];
            let rest = &data[at..];
            let hex = rest.iter().take_while(|b| b.is_ascii_hexdigit()).count();
            let after = &rest[hex..];
            let tail_ok = after.starts_with(b")") || after.starts_with(b"+changes)");
            if (7..=40).contains(&hex)
                && tail_ok
                && let Some(v) = std::str::from_utf8(word).ok().and_then(parse_version)
                && !found.contains(&v)
            {
                found.push(v);
            }
        }
        // The text cannot be longer than this: keep a tail so one split across reads is seen.
        let tail = end.min(96);
        buf.copy_within(end - tail..end, 0);
        keep = tail;
    }
    Ok(found)
}
/// The one version an image carries, if it carries exactly one.
fn image_version(reader: &mut impl Read) -> Option<Version> {
    match scan_versions(reader).ok()?.as_slice() {
        [only] => Some(*only),
        _ => None,
    }
}

// ---- the process table, one process's arguments, and its image -------------------------------

/// One row of the process table.
struct Row {
    pid: u32,
    /// The owner: only this user's processes are ever opened (another user's program is not this
    /// command's business).
    uid: u32,
    elapsed: Option<u64>,
}
/// `[[DD-]HH:]MM:SS` (ps `etime`) in seconds.
fn parse_etime(text: &str) -> Option<u64> {
    let (days, rest) = match text.split_once('-') {
        Some((d, r)) => (d.parse::<u64>().ok()?, r),
        None => (0, text),
    };
    let mut secs = 0;
    for part in rest.split(':') {
        secs = secs * 60 + part.parse::<u64>().ok()?;
    }
    Some(days * 86_400 + secs)
}
fn table() -> Result<Vec<Row>> {
    let out = mdv::process::command("ps")
        .args(["-axo", "pid=,uid=,etime="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .context("start ps")?;
    anyhow::ensure!(out.status.success(), "ps exited with {}", out.status);
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut w = line.split_whitespace();
            Some(Row {
                pid: w.next()?.parse().ok()?,
                uid: w.next()?.parse().ok()?,
                elapsed: parse_etime(w.next()?),
            })
        })
        .collect())
}

/// A process's argument vector and environment, as the OS holds them.
struct Args {
    argv: Vec<String>,
    env: HashMap<String, String>,
}
fn split_cstrings(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}
fn env_map(words: Vec<String>) -> HashMap<String, String> {
    words
        .into_iter()
        .filter_map(|w| {
            w.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect()
}
#[cfg(target_os = "linux")]
fn proc_args(pid: u32) -> Option<Args> {
    let argv = split_cstrings(&std::fs::read(format!("/proc/{pid}/cmdline")).ok()?);
    let env = env_map(split_cstrings(
        &std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default(),
    ));
    (!argv.is_empty()).then_some(Args { argv, env })
}
#[cfg(target_os = "macos")]
fn proc_args(pid: u32) -> Option<Args> {
    let mut mib = [
        1,  /* CTL_KERN */
        49, /* KERN_PROCARGS2 */
        pid as i32,
    ];
    let mut size: libc::size_t = 1 << 20;
    let mut buf = vec![0u8; size];
    // SAFETY: `buf` is valid for `size` bytes; the call writes at most that many.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size < 4 {
        return None;
    }
    buf.truncate(size);
    let argc = i32::from_ne_bytes(buf[..4].try_into().ok()?) as usize;
    // exec path, padding NULs, then argc arguments, then the environment.
    let rest = &buf[4..];
    let path_end = rest.iter().position(|b| *b == 0)?;
    let after_path = &rest[path_end..];
    let skip = after_path.iter().position(|b| *b != 0)?;
    let mut words = split_cstrings(&after_path[skip..]);
    if words.len() < argc || argc == 0 {
        return None;
    }
    let env = words.split_off(argc);
    Some(Args {
        argv: words,
        env: env_map(env),
    })
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn proc_args(_pid: u32) -> Option<Args> {
    None
}

#[cfg(target_os = "linux")]
fn image_path(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .map(|p| {
            let s = p.to_string_lossy();
            PathBuf::from(s.strip_suffix(" (deleted)").unwrap_or(&s).to_string())
        })
}
#[cfg(target_os = "macos")]
fn image_path(pid: u32) -> Option<PathBuf> {
    let mut buf = vec![0u8; 4096];
    // SAFETY: the buffer is valid for the length given; the call writes at most that many bytes.
    let n = unsafe { libc::proc_pidpath(pid as i32, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    buf.truncate(n as usize);
    Some(PathBuf::from(String::from_utf8_lossy(&buf).into_owned()))
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn image_path(_pid: u32) -> Option<PathBuf> {
    None
}

/// A process's image path, its version, and how that was found.
#[cfg(target_os = "linux")]
fn probe(
    pid: u32,
    cache: &mut HashMap<(u64, u64), Option<Version>>,
) -> (Option<PathBuf>, Option<Version>, Source) {
    use std::os::unix::fs::MetadataExt;
    let link = PathBuf::from(format!("/proc/{pid}/exe"));
    let exe = image_path(pid);
    // The link opens the image the process runs, even after its file was replaced.
    let Ok(mut file) = std::fs::File::open(&link) else {
        return (exe, None, Source::Unreadable);
    };
    let key = file.metadata().map(|m| (m.dev(), m.ino())).ok();
    let version = match key.and_then(|k| cache.get(&k).copied()) {
        Some(v) => v,
        None => {
            let v = image_version(&mut file);
            if let Some(k) = key {
                cache.insert(k, v);
            }
            v
        }
    };
    let source = if version.is_some() {
        Source::Image
    } else {
        Source::Unreadable
    };
    (exe, version, source)
}
#[cfg(target_os = "macos")]
fn probe(
    pid: u32,
    cache: &mut HashMap<(u64, u64), Option<Version>>,
) -> (Option<PathBuf>, Option<Version>, Source) {
    use std::os::unix::fs::MetadataExt;
    let Some(exe) = image_path(pid) else {
        return (None, None, Source::Unreadable);
    };
    // SAFETY: proc_bsdinfo is plain data; an all-zero value is valid.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is a properly sized, writable proc_bsdinfo.
    let got = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            std::mem::size_of::<libc::proc_bsdinfo>() as i32,
        )
    };
    let Ok(meta) = std::fs::metadata(&exe) else {
        return (Some(exe), None, Source::Replaced);
    };
    // A replaced file has a new inode change time (rename and copy both set it); an unchanged one
    // is older than the process. Compared to the microsecond: an install followed at once by a
    // launch is an ordinary order.
    let changed = (meta.ctime() as u64, meta.ctime_nsec() as u64);
    let started = (info.pbi_start_tvsec, info.pbi_start_tvusec * 1000);
    if got <= 0 || changed >= started {
        return (Some(exe), None, Source::Replaced);
    }
    let key = (meta.dev(), meta.ino());
    let version = match cache.get(&key).copied() {
        Some(v) => v,
        None => {
            let v = std::fs::File::open(&exe)
                .ok()
                .and_then(|mut f| image_version(&mut f));
            cache.insert(key, v);
            v
        }
    };
    let source = if version.is_some() {
        Source::UnchangedFile
    } else {
        Source::Unreadable
    };
    (Some(exe), version, source)
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn probe(
    _pid: u32,
    _cache: &mut HashMap<(u64, u64), Option<Version>>,
) -> (Option<PathBuf>, Option<Version>, Source) {
    (None, None, Source::Unreadable)
}
fn alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

// ---- which processes are pctl's, and whose state they use ------------------------------------

/// Global options that take a value; they may stand anywhere on the command line.
const VALUE_OPTIONS: [&str; 5] = ["--state", "--tmux", "--theme", "--host", "--machine"];

/// The state a command line names, the flags it carries, and the command words that are left.
struct Parsed {
    state: Option<String>,
    flags: Vec<String>,
    words: Vec<String>,
}
fn parse_args(args: &[String]) -> Parsed {
    let mut p = Parsed {
        state: None,
        flags: vec![],
        words: vec![],
    };
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" {
            p.words.extend(args[i + 1..].iter().cloned());
            break;
        } else if let Some(v) = a.strip_prefix("--state=") {
            p.state = Some(v.to_string());
        } else if VALUE_OPTIONS.contains(&a) {
            if a == "--state" {
                p.state = args.get(i + 1).cloned();
            }
            i += 1;
        } else if a.starts_with('-') && a.len() > 1 {
            p.flags.push(a.to_string());
        } else {
            p.words.push(a.to_string());
        }
        i += 1;
    }
    p
}
fn base(name: &str) -> &str {
    Path::new(name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(name)
}
/// A path as the file system names it (links and `..` resolved), or as given.
fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn state_of(parsed: &Parsed, env: &HashMap<String, String>) -> Option<PathBuf> {
    parsed
        .state
        .as_ref()
        .or_else(|| env.get("PCTL_STATE"))
        .map(PathBuf::from)
        .or_else(|| {
            env.get("HOME")
                .map(|h| PathBuf::from(h).join(".local/state/pctl"))
        })
        .map(|p| canon(&p))
}

/// What a pctl command line is, when it is a long-lived process: `(role, what)`.
fn role_of(p: &Parsed) -> Option<(&'static str, String)> {
    let w: Vec<&str> = p.words.iter().map(String::as_str).collect();
    let watch = p.flags.iter().any(|f| f == "--watch");
    let help = p
        .flags
        .iter()
        .any(|f| matches!(f.as_str(), "--help" | "-h" | "--version" | "-V"));
    if help {
        return None;
    }
    Some(match w.as_slice() {
        ["bridge", ..] => (
            "bridge",
            "bridge (a remote app or browser link to this state)".to_string(),
        ),
        ["web", ..] => (
            "serve",
            "serve (`pctl web`, the phone/browser listener)".to_string(),
        ),
        [] => ("app", "the app".to_string()),
        ["hook", event, ..] | ["session", "hook", event, ..] => {
            ("hook", format!("a session hook ({event})"))
        }
        ["hook"] | ["session", "hook"] => ("hook", "a session hook".to_string()),
        ["deliver-held", name, ..] | ["stall-notice", name, ..] => {
            ("helper", format!("a delivery helper for {name}"))
        }
        [which @ ("task" | "inbox"), "list", ..] if watch => {
            ("watch", format!("a `pctl {which} list --watch` pane"))
        }
        ["inbox"] if !p.flags.iter().any(|f| f == "--json") => {
            ("watch", "an `inbox` pane".to_string())
        }
        _ => return None,
    })
}

/// This user's long-lived pctl processes of `state`: `(pid, elapsed, role, what)`.
fn long_lived(state: &Path, rows: &[Row]) -> Vec<(u32, Option<u64>, &'static str, String)> {
    let me = std::process::id();
    // SAFETY: getuid has no preconditions.
    let mine = unsafe { libc::getuid() };
    let want = canon(state);
    let mut found = vec![];
    for r in rows.iter().filter(|r| r.pid != me && r.uid == mine) {
        let Some(args) = proc_args(r.pid) else {
            continue;
        };
        let argv0 = base(&args.argv[0]).to_string();
        let parsed = parse_args(&args.argv[1..]);
        let named = ["pctl", "msg"].contains(&argv0.as_str())
            || argv0.contains("pctl")
            || image_path(r.pid).is_some_and(|path| {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default();
                ["pctl", "msg"].contains(&name) || name.contains("pctl")
            });
        // A renamed or differently linked copy is still pctl when it carries pctl's own
        // environment and a command line of pctl's shape.
        let marked = args.env.keys().any(|k| k.starts_with("PCTL_"));
        if !(named || marked) {
            continue;
        }
        let Some((role, what)) = role_of(&parsed) else {
            continue;
        };
        // The state the process uses: its option, else its environment, else the default under
        // its own HOME.
        if state_of(&parsed, &args.env).as_deref() == Some(want.as_path()) {
            found.push((r.pid, r.elapsed, role, what));
        }
    }
    found
}

/// Live runners of the task ledger, found in the ledger itself. A runner whose pid is alive but
/// whose identity cannot be established is reported as unknown, never dropped.
struct Runner {
    pid: u32,
    what: String,
    verified: bool,
    task: String,
}
fn runners(rows: &[Row], path: &Path) -> Result<Vec<Runner>> {
    let roster = crate::poh::roster::Log::new(path.to_path_buf()).read()?;
    let mut found = vec![];
    for record in roster.tasks.values() {
        let (Some(run), Some(turn)) = (record.run(), record.turn()) else {
            continue;
        };
        if turn.ended.is_some()
            || run.runner_pid == 0
            || !rows.iter().any(|r| r.pid == run.runner_pid)
        {
            continue;
        }
        let verified = match crate::poh::storage::busy(record) {
            Ok(true) => true,
            // The pid now belongs to another process: this runner is gone.
            Ok(false) => continue,
            Err(_) => false,
        };
        let id: String = record.task.id.chars().take(8).collect();
        let unit = record.task.unit.as_deref().unwrap_or("-");
        found.push(Runner {
            pid: run.runner_pid,
            what: format!(
                "task {id} unit {unit} attempt {} ({})",
                run.attempt, run.harness
            ),
            verified,
            task: record.task.id.clone(),
        });
    }
    found.sort_by_key(|f| f.pid);
    found.dedup_by_key(|f| f.pid);
    Ok(found)
}

fn report(found: &[Found]) -> Value {
    let rows: Vec<Value> = found
        .iter()
        .map(|f| {
            let verdict = judge(f.version);
            json!({"pid":f.pid,"role":f.role,"what":f.what,"elapsed_secs":f.elapsed,"exe":f.exe,
                "state":f.state,"inspect_command":f.inspect_command,"end_command":f.end_command,
                "version":f.version.map(show),"source":f.source.word(),
                "older":verdict != Verdict::Fine,
                "reason":match verdict {
                    Verdict::Fine => Value::Null,
                    Verdict::Older => json!(format!("older than {}", show(FIRST_TOLERANT))),
                    Verdict::Unknown => json!(match f.source {
                        Source::Replaced => "its binary changed after it started and its version cannot be read back; treated as older",
                        Source::IdentityUnknown => "the task ledger names it but its identity could not be established; treated as older",
                        _ => "its version could not be read; treated as older",
                    }),
                }})
        })
        .collect();
    let blocking = rows.iter().filter(|r| r["older"] == true).count();
    json!({"ok":blocking == 0,"first_tolerant":show(FIRST_TOLERANT),"this":crate::VERSION,
        "state":null,"blocking":blocking,"processes":rows})
}

/// The answer, and whether replacing the binary may go ahead. `explicit`: the state was named
/// (`--state` or `PCTL_STATE`), so the task ledger must be inside it as every task command requires.
/// Nothing is created: no state folder, no registry, no lock.
pub fn check(state: &Path, explicit: bool) -> Result<(Value, bool), Failure> {
    if explicit {
        crate::poh::check_explicit_state(state)
            .map_err(|e| Failure::new("ledger_outside_state", e))?;
    }
    let rows = table().map_err(|e| Failure::new("process_list_failed", e))?;
    let ledger_path = crate::poh::roster::path()
        .and_then(|p| Ok(std::env::current_dir()?.join(p)))
        .map_err(|e| Failure::new("ledger_unreadable", e))?;
    let xdg = ledger_path.ancestors().nth(3).ok_or_else(|| {
        Failure::new(
            "ledger_unreadable",
            "task ledger has no state-home directory",
        )
    })?;
    let executable = std::env::current_exe().map_err(|e| Failure::new("command_unavailable", e))?;
    let ledger = runners(&rows, &ledger_path).map_err(|e| Failure::new("ledger_unreadable", e))?;
    let elapsed = |pid: u32| rows.iter().find(|r| r.pid == pid).and_then(|r| r.elapsed);
    // SAFETY: getuid has no preconditions.
    let mine = unsafe { libc::getuid() };
    let mut cache = HashMap::new();
    let mut found = vec![];
    for Runner {
        pid,
        what,
        verified,
        task,
    } in ledger
    {
        let owner = rows.iter().find(|r| r.pid == pid).map_or(mine, |r| r.uid);
        let (actual_state, command_state) = (owner == mine)
            .then(|| proc_args(pid))
            .flatten()
            .map(|args| {
                let parsed = parse_args(&args.argv[1..]);
                let explicit = parsed.state.is_some() || args.env.contains_key("PCTL_STATE");
                let state = state_of(&parsed, &args.env);
                (state.clone(), state.filter(|_| explicit))
            })
            .unwrap_or_default();
        let context = format!(
            "env -u PCTL_STATE XDG_STATE_HOME={} {}{}",
            crate::shell_quote(&xdg.to_string_lossy()),
            crate::shell_quote(&executable.to_string_lossy()),
            command_state
                .as_ref()
                .map(|p| format!(" --state {}", crate::shell_quote(&p.to_string_lossy())))
                .unwrap_or_default(),
        );
        let (exe, version, source) = if owner != mine {
            // Never open another user's program; its version is unknown, so it waits.
            (None, None, Source::Unreadable)
        } else if !verified {
            (None, None, Source::IdentityUnknown)
        } else {
            probe(pid, &mut cache)
        };
        found.push(Found {
            pid,
            role: "runner",
            state: actual_state,
            inspect_command: format!("{context} task get {}", crate::shell_quote(&task)),
            end_command: format!("{context} task cancel {}", crate::shell_quote(&task)),
            what: if owner != mine {
                format!("{what} (owned by another user)")
            } else {
                what
            },
            elapsed: elapsed(pid),
            exe,
            version,
            source,
        });
    }
    for (pid, elapsed, role, what) in long_lived(state, &rows) {
        if found.iter().any(|f| f.pid == pid) {
            continue;
        }
        let (exe, version, source) = probe(pid, &mut cache);
        // Gone since the table was read: nothing to wait for.
        if version.is_none() && !alive(pid) {
            continue;
        }
        found.push(Found {
            pid,
            role,
            state: Some(canon(state)),
            inspect_command: format!("ps -p {pid} -o pid=,etime=,command="),
            end_command: format!("kill -TERM {pid}"),
            what,
            elapsed,
            exe,
            version,
            source,
        });
    }
    let mut v = report(&found);
    v["state"] = json!(state);
    v["task_ledger"] = json!(ledger_path);
    let ok = v["ok"] == true;
    Ok((v, ok))
}

fn span(secs: u64) -> String {
    match secs {
        0..=119 => format!("{secs}s"),
        120..=7199 => format!("{}m", secs / 60),
        7200..=172_799 => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
        _ => format!("{}d{}h", secs / 86_400, secs % 86_400 / 3600),
    }
}

/// One line per process, for a person: pid, version, how long it has run, what it is, and
/// whether replacing the binary waits for it.
pub fn lines(v: &Value) -> Vec<String> {
    v["processes"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| {
            format!(
                "{} {} {} up {} {} {}{} state {}; inspect: `{}`; end: `{}`",
                p["pid"],
                p["role"].as_str().unwrap_or("?"),
                p["version"].as_str().unwrap_or("unknown"),
                p["elapsed_secs"].as_u64().map_or("?".into(), span),
                p["what"].as_str().unwrap_or("?"),
                if p["older"] == true { "WAIT" } else { "ok" },
                p["reason"]
                    .as_str()
                    .map(|r| format!(" ({r})"))
                    .unwrap_or_default(),
                p["state"].as_str().unwrap_or("unknown"),
                p["inspect_command"].as_str().unwrap_or("unknown"),
                p["end_command"].as_str().unwrap_or("unknown"),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_version_is_three_numbers_and_nothing_else() {
        assert_eq!(parse_version("0.13.1"), Some((0, 13, 1)));
        assert_eq!(parse_version("0.12.10 (abc1234)"), Some((0, 12, 10)));
        assert_eq!(parse_version("0.13.1-rc1"), Some((0, 13, 1)));
        assert_eq!(parse_version("0.13.1+meta"), Some((0, 13, 1)));
        for bad in [
            "pctl dev",
            "",
            "9garbage13garbage1",
            "1.2",
            "1.2.3.4",
            "1..3",
            "a.b.c",
            "1.2.x",
            "-1.2.3",
            "1.2.3garbage",
        ] {
            assert_eq!(parse_version(bad), None, "{bad}");
        }
        // The old parser took any three digit groups.
        assert_eq!(parse_version("pctl 9garbage13garbage1"), None);
    }
    #[test]
    fn only_versions_that_tolerate_unknown_kinds_are_fine() {
        assert_eq!(judge(Some((0, 13, 0))), Verdict::Older);
        assert_eq!(judge(Some((0, 12, 10))), Verdict::Older);
        assert_eq!(judge(Some((0, 13, 1))), Verdict::Fine);
        assert_eq!(judge(Some((0, 13, 10))), Verdict::Fine);
        assert_eq!(judge(Some((0, 14, 0))), Verdict::Fine);
        assert_eq!(judge(None), Verdict::Unknown);
    }
    #[test]
    fn an_image_carries_its_version_in_the_text_the_flag_prints() {
        let scan = |bytes: &[u8]| image_version(&mut &bytes[..]);
        assert_eq!(scan(b"\0\0pctl 0.13.1 (e71cb1a)\0 junk"), Some((0, 13, 1)));
        assert_eq!(scan(b"xx0.12.10 (abc1234+changes)\0"), Some((0, 12, 10)));
        // The same text twice is one version; two different ones, none, or a near miss is unknown.
        assert_eq!(
            scan(b"0.13.1 (e71cb1a) .. 0.13.1 (e71cb1a)"),
            Some((0, 13, 1))
        );
        assert_eq!(scan(b"0.13.1 (e71cb1a) .. 0.12.9 (abc1234)"), None);
        assert_eq!(scan(b"no version here"), None);
        assert_eq!(scan(b"0.13.1 (xyz)"), None);
        // Strings sit packed in the image, so text may run right into the version; a number that
        // runs into it makes the readings disagree, and disagreeing readings are unknown.
        assert_eq!(scan(b"abc0.13.1 (e71cb1a)"), Some((0, 13, 1)));
        assert_eq!(scan(b"9 0.13.1 (e71cb1a) 90.13.1 (e71cb1a)"), None);
        // Split across the read boundary.
        let mut big = vec![b'x'; (1 << 20) - 5];
        big.extend_from_slice(b"0.13.1 (e71cb1a)");
        assert_eq!(scan(&big), Some((0, 13, 1)));
    }
    #[test]
    fn an_old_or_unreadable_process_blocks_and_a_current_one_does_not() {
        let row = |pid, version, source| Found {
            pid,
            role: "runner",
            state: Some("/state".into()),
            inspect_command: format!("inspect {pid}"),
            end_command: format!("end {pid}"),
            what: "task 12345678 unit u attempt 1 (codex)".into(),
            elapsed: Some(7500),
            exe: None,
            version,
            source,
        };
        let v = report(&[row(1, Some((0, 13, 1)), Source::Image)]);
        assert_eq!((&v["ok"], &v["blocking"]), (&json!(true), &json!(0)));
        let v = report(&[
            row(1, Some((0, 13, 1)), Source::Image),
            row(2, Some((0, 13, 0)), Source::Image),
            row(3, None, Source::Replaced),
            row(4, None, Source::IdentityUnknown),
        ]);
        assert_eq!((&v["ok"], &v["blocking"]), (&json!(false), &json!(3)));
        assert_eq!(v["processes"][1]["reason"], "older than 0.13.1");
        assert!(
            v["processes"][2]["reason"]
                .as_str()
                .unwrap()
                .contains("changed after it started")
        );
        assert!(
            v["processes"][3]["reason"]
                .as_str()
                .unwrap()
                .contains("identity could not be established")
        );
        let text = lines(&v);
        assert_eq!(text.len(), 4);
        assert!(text[0].contains("ok") && text[1].contains("WAIT") && text[2].contains("unknown"));
        assert!(
            text[1].contains("up 2h05m") && text[1].contains("task 12345678 unit u"),
            "{}",
            text[1]
        );
    }
    #[test]
    fn command_lines_say_what_the_process_is() {
        let parsed =
            |t: &str| parse_args(&t.split_whitespace().map(String::from).collect::<Vec<_>>());
        let is = |t: &str| role_of(&parsed(t));
        assert_eq!(is("--state /s/a bridge").unwrap().0, "bridge");
        // The option may follow the command.
        assert_eq!(parsed("bridge --state /s/a").state.as_deref(), Some("/s/a"));
        assert_eq!(is("bridge --state /s/a").unwrap().0, "bridge");
        assert_eq!(parsed("--state=/s/a bridge").state.as_deref(), Some("/s/a"));
        assert_eq!(is("web --listen 127.0.0.1:1").unwrap().0, "serve");
        assert_eq!(is("--tmux /t").unwrap().0, "app");
        assert_eq!(is("session hook --refresh-observe").unwrap().0, "hook");
        assert_eq!(
            is("hook pane.exited").unwrap().1,
            "a session hook (pane.exited)"
        );
        assert_eq!(is("deliver-held w run 3 bin").unwrap().0, "helper");
        assert_eq!(is("task list --watch").unwrap().0, "watch");
        assert_eq!(is("inbox list --watch").unwrap().0, "watch");
        assert_eq!(is("inbox --watch").unwrap().0, "watch");
        assert_eq!(is("inbox").unwrap().0, "watch");
        // Short commands, help and version are nothing to wait for.
        assert!(is("session list").is_none());
        assert!(is("task list").is_none());
        assert!(is("inbox --json").is_none());
        assert!(is("--help").is_none() && is("--version").is_none());
    }
    #[test]
    fn elapsed_time_is_read_from_ps() {
        assert_eq!(parse_etime("05:07"), Some(307));
        assert_eq!(parse_etime("1:02:03"), Some(3723));
        assert_eq!(parse_etime("2-01:00:00"), Some(2 * 86_400 + 3600));
        assert_eq!(parse_etime("x"), None);
    }
}
