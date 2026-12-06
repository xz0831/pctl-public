//! The program in the foreground of a shell session's terminal, when it is an agent harness the
//! person started there. Read from the kernel (the process table), a few calls for the shell's own
//! descendants, and a terminal/session snapshot before restart: no `ps`, nothing timed. The tmux
//! pane command is not enough: Claude Code's file is named by its version, so tmux reports `2.1.308`.
use std::collections::{HashMap, HashSet, VecDeque};

/// A known harness in the foreground of a shell session, and when it started (epoch seconds).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Foreground {
    pub harness: &'static str,
    pub since: u64,
    /// Its process: two sightings with the same one saw the same agent.
    pub pid: i64,
}

/// What the kernel says of one process.
#[derive(Clone)]
struct Proc {
    exited: bool,
    ppid: i64,
    sid: i64,
    tty: Option<i64>,
    birth: (u64, u64),
    pgid: i64,
    /// The foreground process group of the terminal the process has.
    tpgid: i64,
    /// The name of the executable image, and the name the program was started by (`argv[0]`): Claude
    /// Code's file is named by its version, so the first says `2.1.308` and only the second `claude`.
    comm: String,
    /// The kernel's executable path when available, independent of argv[0].
    executable: Option<String>,
    /// Arguments only, including an interpreter's script/module; never the process environment.
    argv: Vec<String>,
    start: u64,
}

/// The nearest harness below another harness, bounded by the registered run's process.
#[derive(Clone, Copy, Debug)]
pub struct Child {
    pub program: &'static str,
    pub pid: i64,
}

#[derive(Clone, Debug)]
pub struct Detached {
    pub program: String,
    pub pid: i64,
    /// Nearest harness below the gateway transport; generic detached policy ignores it.
    pub child: Option<Child>,
    /// The observed ancestry crossed Hermes's gateway transport before reaching a reaper.
    pub gateway: bool,
}

#[derive(Clone, Debug)]
pub enum Caller {
    Session,
    Child(Child),
    Detached(Detached),
}

pub fn caller_of(root: i64, runs: &[i64]) -> Option<Caller> {
    caller_in(root, runs, i64::from(std::process::id()), info)
}

fn caller_in(
    root: i64,
    runs: &[i64],
    mut pid: i64,
    read: impl Fn(i64) -> Option<Proc>,
) -> Option<Caller> {
    let mut nearest = None;
    let mut detached_child = None;
    let mut gateway = false;
    let mut harnesses = 0;
    for _ in 0..128 {
        if pid != root && runs.contains(&pid) {
            return None;
        }
        let p = read(pid)?;
        if let Some(program) = harness_of_proc(&p) {
            // Standalone OpenCode's private server is a transport below the same harness.
            let private_server = program == "opencode"
                && p.argv.get(1).is_some_and(|arg| arg == "serve")
                && read(p.ppid).is_some_and(|parent| harness_of_proc(&parent) == Some("opencode"));
            if pid == root || !private_server {
                harnesses += 1;
                nearest.get_or_insert(Child { program, pid });
                if program == "hermes" && p.argv.windows(2).any(|args| args == ["gateway", "run"]) {
                    gateway = true;
                } else {
                    detached_child.get_or_insert(Child { program, pid });
                }
            }
        }
        if pid == root {
            return Some(match nearest {
                Some(child) if harnesses > 1 => Caller::Child(child),
                _ => Caller::Session,
            });
        }
        if p.ppid == 1
            || (!runs.contains(&p.ppid) && read(p.ppid).is_some_and(|parent| is_reaper(&parent)))
        {
            let name = p
                .argv
                .first()
                .filter(|arg| !arg.is_empty())
                .unwrap_or(&p.comm);
            let program: String = std::path::Path::new(name)
                .file_name()?
                .to_str()?
                .chars()
                .filter(|c| c.is_alphanumeric() || "._-".contains(*c))
                .take(64)
                .collect();
            if program.is_empty() {
                return None;
            }
            return Some(Caller::Detached(Detached {
                program,
                pid,
                child: detached_child,
                gateway,
            }));
        }
        if p.ppid < 1 || p.ppid == pid {
            break;
        }
        pid = p.ppid;
    }
    None
}

fn is_reaper(p: &Proc) -> bool {
    std::iter::once(&p.comm).chain(p.argv.first()).any(|name| {
        matches!(
            std::path::Path::new(name)
                .file_name()
                .and_then(|n| n.to_str()),
            Some("systemd" | "launchd" | "init")
        )
    })
}

/// The harness a process name stands for.
fn harness_of(name: &str) -> Option<&'static str> {
    let name = std::path::Path::new(name).file_name()?.to_str()?;
    crate::session::HARNESSES.into_iter().find(|h| name == *h)
}

/// Hermes's launcher execs its bootstrap as `python3 -I -c <code> <args>`; the code ends by
/// running `hermes_cli.main`, unless the arguments ask it for a module or its runtime command.
fn hermes_launcher(argv: &[String]) -> Option<&'static str> {
    let [_, isolated, command, code, args @ ..] = argv else {
        return None;
    };
    (isolated == "-I"
        && command == "-c"
        && code
            .lines()
            .any(|l| l == "from hermes_cli.main import main")
        && !args
            .first()
            .is_some_and(|a| ["--run-module", "--print-runtime-command"].contains(&a.as_str())))
    .then_some("hermes")
}

/// The harness a process is: by its image name, by the name it was started by, or (an interpreter
/// running a harness's script, as an npm install does) by the script.
fn harness_of_proc(p: &Proc) -> Option<&'static str> {
    harness_of(&p.comm)
        .or_else(|| harness_of(p.argv.first()?))
        .or_else(|| {
            let interpreter = std::path::Path::new(p.argv.first()?)
                .file_name()?
                .to_str()?
                .to_ascii_lowercase();
            // (macOS starts a framework Python under the name `Python`.)
            let runs_scripts = ["node", "bun", "deno", "sh", "bash"]
                .contains(&interpreter.as_str())
                || interpreter.starts_with("python");
            runs_scripts
                .then(|| p.argv.get(1).and_then(|s| harness_of(s)))
                .flatten()
                .or_else(|| hermes_launcher(&p.argv).filter(|_| interpreter.starts_with("python")))
        })
}

fn infrastructure(p: &Proc) -> bool {
    // A name or argv[0] can be borrowed by real work; only the system image is a sleep guard.
    if p.executable.as_deref() == Some("/usr/bin/caffeinate") {
        return true;
    }
    let known = |name: &str| {
        let name = std::path::Path::new(name)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase();
        // A package as npm runs it: `@drawio/mcp@1.6.1`, `desktop-commander@latest`.
        let name = name.split('@').next().unwrap_or_default();
        name.ends_with("-mcp")
            || name.ends_with("_mcp")
            || [
                "mcp",
                "desktop-commander",
                "drawio",
                "server-pdf",
                "node_repl",
                "codex_oracle",
                "codex-code-mode-host",
                "cua_node",
                "skycomputeruseclient",
            ]
            .iter()
            .any(|signature| {
                name.strip_prefix(signature).is_some_and(|suffix| {
                    suffix.is_empty() || suffix.starts_with(['.', '-', '_', ' '])
                })
            })
    };
    if p.argv.first().is_some_and(|a| known(a)) {
        return true;
    }
    let Some(program) = p
        .argv
        .first()
        .and_then(|a| std::path::Path::new(a).file_name())
        .and_then(|s| s.to_str())
    else {
        return false;
    };
    let package_runner = ["npm", "npx", "uv", "uvx"].contains(&program)
        || p.argv.first().is_some_and(|a| a.starts_with("npm exec "))
        || p.argv
            .get(1)
            .and_then(|a| std::path::Path::new(a).file_name())
            .is_some_and(|s| s == "npm-cli.js" || s == "npx-cli.js");
    if package_runner {
        let package = p
            .argv
            .iter()
            .flat_map(|a| a.split_whitespace())
            .find(|arg| {
                let name = std::path::Path::new(arg)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default();
                !arg.starts_with('-')
                    && ![
                        "node",
                        "npm",
                        "npx",
                        "npm-cli.js",
                        "npx-cli.js",
                        "exec",
                        "uv",
                        "uvx",
                        "tool",
                        "run",
                    ]
                    .contains(&name)
            });
        return package
            .is_some_and(|name| name.starts_with("@modelcontextprotocol/") || known(name));
    }
    // A tool started as its own MCP server (`codex mcp-server`, `rea mcp`), and OpenCode's backend.
    let serves =
        |arg: Option<&String>| arg.is_some_and(|s| matches!(s.as_str(), "mcp" | "mcp-server"));
    if serves(p.argv.get(1)) || program == "opencode" && p.argv.get(1).is_some_and(|s| s == "serve")
    {
        return true;
    }
    if ["node", "bun", "deno", "sh", "bash"].contains(&program)
        || program.to_ascii_lowercase().starts_with("python")
    {
        let script = script_arg(&p.argv);
        let after = script.and_then(|s| p.argv.iter().position(|a| std::ptr::eq(a, s)));
        let script_path = script.map(std::path::Path::new);
        return script.is_some_and(|s| {
            !s.starts_with('-')
                && (known(s)
                    || serves(after.and_then(|i| p.argv.get(i + 1)))
                    // A plugin's server started from its own folder: `node ./mcp/server.mjs`.
                    || script_path.is_some_and(|path| {
                        path.parent().and_then(|d| d.file_name()).is_some_and(|d| d == "mcp")
                            && path.is_relative()
                            && path.file_name().is_some_and(|name| {
                                name == "server.mjs" || name == "server.bundle.mjs" || name == "launch.mjs"
                            })
                    })
                    || ["/.codex/", "/.claude/", "/.opencode/"]
                        .iter()
                        .any(|root| s.contains(root))
                        && std::path::Path::new(s).file_name().is_some_and(|name| {
                            name == "server.mjs" || name == "server.bundle.mjs"
                        })
                    || s.contains("/node_modules/@modelcontextprotocol/")
                    || s.contains("/node_modules/")
                        && std::path::Path::new(s)
                            .components()
                            .any(|part| known(&part.as_os_str().to_string_lossy())))
        });
    }
    false
}

/// Interpreter options with no script (eval/print/command) never identify a helper.
fn script_arg(argv: &[String]) -> Option<&String> {
    let mut args = argv.iter().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" | "-m" => return args.next(),
            "--no-warnings"
            | "--enable-source-maps"
            | "--experimental-vm-modules"
            | "-u"
            | "-B" => {}
            "--require" | "-r" | "--import" | "--loader" | "--experimental-loader" => {
                args.next()?;
            }
            _ if arg.starts_with("--no-warnings=")
                || arg.starts_with("--require=")
                || arg.starts_with("--import=")
                || arg.starts_with("--loader=")
                || arg.starts_with("--experimental-loader=") => {}
            _ if arg.starts_with('-') => return None,
            _ => return Some(arg),
        }
    }
    None
}

fn harness_argv(p: &Proc) -> Option<&'static str> {
    harness_of(p.argv.first()?).or_else(|| {
        let program = std::path::Path::new(p.argv.first()?)
            .file_name()?
            .to_str()?
            .to_ascii_lowercase();
        (["node", "bun", "deno", "sh", "bash"].contains(&program.as_str())
            || program.starts_with("python"))
        .then(|| script_arg(&p.argv).and_then(|s| harness_of(s)))
        .flatten()
        .or_else(|| hermes_launcher(&p.argv).filter(|_| program.starts_with("python")))
    })
}

/// agent-on waits above the real harness; counting it as a harness would invent a nested caller.
fn agent_on_launcher(p: &Proc) -> Option<&'static str> {
    let program = std::path::Path::new(p.argv.first()?)
        .file_name()?
        .to_str()?;
    if program.to_ascii_lowercase().starts_with("python") {
        let args = &p.argv[1..];
        let at = usize::from(args.first().is_some_and(|a| a == "-P"));
        if args.get(at).is_some_and(|a| a == "-m")
            && args.get(at + 1).is_some_and(|a| a == "agent_on")
        {
            return crate::session::agent_on_command("agent-on", &args[at + 2..])
                .map(|launch| launch.harness);
        }
        return None;
    }
    crate::session::agent_on_command(program, &p.argv[1..]).map(|launch| launch.harness)
}

fn hermes_renderer(child: &Proc, parent: &Proc) -> bool {
    if harness_argv(parent) != Some("hermes") {
        return false;
    }
    let Some(program) = child
        .argv
        .first()
        .and_then(|s| std::path::Path::new(s).file_name())
    else {
        return false;
    };
    if program != "node" {
        return false;
    }
    let mut args = child.argv.iter().skip(1);
    let Some(script) = args.next().and_then(|arg| {
        if arg == "--expose-gc" {
            args.next()
        } else {
            Some(arg)
        }
    }) else {
        return false;
    };
    let script = std::path::Path::new(script);
    script.is_absolute() && script.ends_with("ui-tui/dist/entry.js") && args.next().is_none()
}

fn interpreter(program: &str) -> bool {
    ["node", "bun", "deno", "sh", "bash", "zsh", "dash", "fish"].contains(&program)
        || program.to_ascii_lowercase().starts_with("python")
}

fn basename(path: &str) -> Option<&str> {
    std::path::Path::new(path).file_name()?.to_str()
}

fn helper_path(p: &Proc) -> Option<String> {
    let executable = p.executable.as_deref()?;
    if !std::path::Path::new(executable).is_absolute() || executable.ends_with(" (deleted)") {
        return None;
    }
    let image = std::fs::canonicalize(executable).ok()?;
    let program = image.file_name()?.to_str()?;
    if interpreter(program) {
        let script = std::path::Path::new(script_arg(&p.argv)?);
        return script
            .is_absolute()
            .then(|| std::fs::canonicalize(script).ok())?
            .and_then(|path| path.to_str().map(str::to_owned));
    }
    image.to_str().map(str::to_owned)
}

fn command_execution(p: &Proc) -> bool {
    let program = p
        .executable
        .as_deref()
        .or_else(|| p.argv.first().map(String::as_str))
        .and_then(basename)
        .unwrap_or_default();
    interpreter(program)
        && p.argv
            .iter()
            .skip(1)
            .take_while(|a| a.starts_with('-'))
            .any(|a| {
                matches!(a.as_str(), "--eval" | "--print" | "-e" | "-p")
                    || a.starts_with('-') && !a.starts_with("--") && a.contains('c')
            })
}

struct Work {
    pid: i64,
    name: String,
    reason: &'static str,
    parent: i64,
    path: Option<String>,
    allowlist_path: Option<String>,
}

#[cfg(test)]
fn work_in_snapshot(
    root: i64,
    procs: &HashMap<i64, Proc>,
) -> Result<Vec<(i64, String)>, &'static str> {
    Ok(classify_work(
        root,
        procs,
        &crate::refresh::Policy::default().helper_allowlist,
    )?
    .into_iter()
    .map(|w| (w.pid, w.name))
    .collect())
}

fn classify_work(
    root: i64,
    procs: &HashMap<i64, Proc>,
    helpers: &[String],
) -> Result<Vec<Work>, &'static str> {
    let top = procs.get(&root).ok_or("pane process unavailable")?;
    if top.exited {
        return Ok(Vec::new());
    }
    let launcher = agent_on_launcher(top).or_else(|| {
        top.argv
            .first()
            .and_then(|program| std::path::Path::new(program).file_name())
            .and_then(|s| s.to_str())
            .filter(|s| ["node", "bun"].contains(s))
            .and_then(|_| script_arg(&top.argv))
            .and_then(|script| std::path::Path::new(script).file_stem())
            .and_then(|s| s.to_str())
            .and_then(harness_of)
            .filter(|h| ["codex", "opencode"].contains(h))
    });
    let mut primary = harness_argv(top).is_some() && launcher.is_none();
    let may_have_primary_child = launcher.is_some() || top.pgid != top.tpgid;
    let mut by_parent: HashMap<i64, Vec<i64>> = HashMap::new();
    for (&pid, p) in procs {
        by_parent.entry(p.ppid).or_default().push(pid);
    }
    let mut queue = VecDeque::from([root]);
    let mut seen = HashSet::new();
    let mut allowed = HashSet::new();
    if primary || launcher.is_some() {
        allowed.insert(root);
    }
    while let Some(pid) = queue.pop_front() {
        if !seen.insert(pid) {
            continue;
        }
        if seen.len() > 4096 {
            return Err("process tree exceeds inspection limit");
        }
        let p = procs.get(&pid).ok_or("process details unavailable")?;
        if p.exited {
            continue;
        }
        if pid != root
            && !primary
            && may_have_primary_child
            && let Some(harness) = harness_argv(p)
            && launcher.is_none_or(|h| h == harness)
            && p.pgid == top.tpgid
        {
            primary = true;
            allowed.insert(pid);
        } else if allowed.contains(&p.ppid)
            && !command_execution(p)
            && !p
                .executable
                .as_deref()
                .is_some_and(|path| !std::path::Path::new(path).is_absolute())
            && !p
                .executable
                .as_deref()
                .is_some_and(|path| path.ends_with(" (deleted)"))
            && (infrastructure(p)
                || helper_path(p).is_some_and(|path| helpers.contains(&path))
                || procs
                    .get(&p.ppid)
                    .is_some_and(|parent| hermes_renderer(p, parent)))
        {
            allowed.insert(pid);
        }
        queue.extend(by_parent.get(&pid).into_iter().flatten().copied());
    }
    let mut work: Vec<_> = procs
        .iter()
        .filter(|(pid, p)| {
            **pid != root
                && !p.exited
                && !allowed.contains(pid)
                && (seen.contains(pid)
                    || top.tty.is_some() && p.tty == top.tty
                    || top.sid > 0 && p.sid == top.sid)
        })
        .map(|(&pid, p)| {
            let reason = if !seen.contains(&pid) || !seen.contains(&p.ppid) {
                "no_harness_parent_chain"
            } else if !allowed.contains(&p.ppid) {
                "parent_is_other_work"
            } else if p
                .executable
                .as_deref()
                .is_some_and(|path| !std::path::Path::new(path).is_absolute())
            {
                "executable_path_relative"
            } else if p
                .executable
                .as_deref()
                .is_some_and(|path| path.ends_with(" (deleted)"))
            {
                "executable_deleted"
            } else if command_execution(p) {
                "running_command"
            } else {
                "helper_provenance_unconfirmed"
            };
            let path = helper_path(p);
            Work {
                pid,
                name: p.comm.clone(),
                reason,
                parent: p.ppid,
                path: path.clone().or_else(|| p.executable.clone()),
                allowlist_path: (reason == "helper_provenance_unconfirmed"
                    && harness_argv(p).is_none()
                    && !p
                        .executable
                        .as_deref()
                        .and_then(basename)
                        .is_some_and(|name| ["sh", "bash", "zsh", "dash", "fish"].contains(&name)))
                .then_some(path)
                .flatten(),
            }
        })
        .collect();
    if work.len() > 4096 {
        return Err("pane processes exceed inspection limit");
    }
    work.sort_by_key(|w| w.pid);
    Ok(work)
}

fn pane_work(root: i64, helpers: &[String]) -> Result<Vec<Work>, &'static str> {
    let mut procs: HashMap<_, _> = all_pids()
        .ok_or("process list unavailable")?
        .into_iter()
        .filter_map(|pid| process_info(pid, false).map(|p| (pid, p)))
        .collect();
    let top = procs.get(&root).ok_or("pane process unavailable")?.clone();
    let mut descendants = HashSet::from([root]);
    loop {
        let before = descendants.len();
        for (&pid, p) in &procs {
            if descendants.contains(&p.ppid) {
                descendants.insert(pid);
            }
        }
        if descendants.len() > 4096 {
            return Err("process tree exceeds inspection limit");
        }
        if descendants.len() == before {
            break;
        }
    }
    procs.retain(|pid, p| {
        descendants.contains(pid)
            || top.tty.is_some() && p.tty == top.tty
            || top.sid > 0 && p.sid == top.sid
    });
    if procs.len() > 4096 {
        return Err("pane processes exceed inspection limit");
    }
    // Only pane-related processes need arguments, and a reused PID must not inherit an exemption.
    for (&pid, p) in &mut procs {
        if p.exited {
            continue;
        }
        let fresh = info(pid)
            .filter(|fresh| fresh.birth == p.birth)
            .ok_or("process changed during inspection")?;
        *p = fresh;
    }
    classify_work(root, &procs, helpers)
}

/// Fresh evidence: helper processes are allowed, but work they launch is still inspected.
pub fn work_blockers(pane_pid: &str) -> Vec<String> {
    let policy = match crate::refresh::Policy::load() {
        Ok(p) => p,
        Err(e) => return vec![format!("pane_work_unknown: helper policy unavailable: {e}")],
    };
    let result = pane_pid
        .parse::<i64>()
        .ok()
        .filter(|p| *p > 0)
        .ok_or("invalid pane process")
        .and_then(|pid| pane_work(pid, &policy.helper_allowlist));
    match result {
        Ok(work) => work
            .into_iter()
            .map(|w| {
                let mut line = format!(
                    "pane_has_other_work: {} ({}); reason={}; parent={}",
                    w.name, w.pid, w.reason, w.parent
                );
                if let Some(path) = w.path {
                    line.push_str(&format!("; path={}", serde_json::to_string(&path).unwrap_or_default()));
                }
                if let Some(path) = w.allowlist_path {
                    line.push_str(&format!(
                        "; refresh.helper_allowlist add {}; adding it exempts every process at that path in every session",
                        serde_json::to_string(&path).unwrap_or_default()
                    ));
                }
                line
            })
            .collect(),
        Err(why) => vec![format!("pane_work_unknown: {why}")],
    }
}

type Kept = Vec<(String, std::time::Instant, Option<Foreground>)>;
static KEPT: std::sync::Mutex<Kept> = std::sync::Mutex::new(Vec::new());

/// `scan`, kept for a moment per shell: one list pass asks several times about the same session.
pub fn of_pane(pane_pid: &str) -> Option<Foreground> {
    {
        let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
        kept.retain(|(_, at, _)| at.elapsed() < std::time::Duration::from_millis(250));
        if let Some((_, _, f)) = kept.iter().find(|(p, ..)| p == pane_pid) {
            return *f;
        }
    }
    of_pane_now(pane_pid)
}

/// `scan` read now, not from what was kept: for the moment before something is typed, and for the
/// one that watches for a change (the list that follows must show what it found).
pub fn of_pane_now(pane_pid: &str) -> Option<Foreground> {
    let f = scan(pane_pid);
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    kept.retain(|(p, ..)| p != pane_pid);
    kept.push((pane_pid.to_string(), std::time::Instant::now(), f));
    f
}

pub(crate) fn pane_in_foreground(pane_pid: &str) -> bool {
    pane_pid
        .parse()
        .ok()
        .and_then(info)
        .is_some_and(|p| !p.exited && p.pgid > 0 && p.pgid == p.tpgid)
}

/// The harness in the foreground of the terminal of the shell `pane_pid`, if any. A harness in the
/// background (`claude &`) or one the shell is not the parent of does not count.
fn scan(pane_pid: &str) -> Option<Foreground> {
    let shell: i64 = pane_pid.parse().ok().filter(|p| *p > 0)?;
    let top = info(shell)?;
    let mut queue: VecDeque<(i64, u8)> = children(shell)
        .unwrap_or_default()
        .into_iter()
        .map(|c| (c, 1))
        .collect();
    let mut seen = 0;
    while let Some((pid, depth)) = queue.pop_front() {
        seen += 1;
        if seen > 64 {
            break;
        }
        let Some(p) = info(pid) else { continue };
        if p.exited {
            continue;
        }
        if let Some(harness) = harness_of_proc(&p)
            && p.pgid == top.tpgid
        {
            return Some(Foreground {
                harness,
                since: p.start,
                pid,
            });
        }
        if depth < 4 {
            queue.extend(
                children(pid)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|c| (c, depth + 1)),
            );
        }
    }
    None
}

fn info(pid: i64) -> Option<Proc> {
    process_info(pid, true)
}

/// The kernel's start stamp of `pid` (macOS proc info, Linux /proc stat start time): with the pid
/// it names one process lifetime, so a reused pid never passes for the old process.
pub(crate) fn kernel_birth(pid: i64) -> Option<(u64, u64)> {
    process_info(pid, false)
        .filter(|p| !p.exited)
        .map(|p| p.birth)
}

#[cfg(target_os = "macos")]
fn process_info(pid: i64, arguments: bool) -> Option<Proc> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let mut bsd = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    // SAFETY: the buffer is a proc_bsdinfo of `size` bytes; the call writes at most that many.
    let got = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            bsd.as_mut_ptr().cast(),
            size,
        )
    };
    if got != size {
        return None;
    }
    // SAFETY: the call filled all `size` bytes.
    let bsd = unsafe { bsd.assume_init() };
    let mut name = [0u8; 64];
    // SAFETY: the buffer holds 64 bytes; the call writes a NUL-terminated name of at most that.
    let n = unsafe { libc::proc_name(pid, name.as_mut_ptr().cast(), 64) };
    let comm = String::from_utf8_lossy(&name[..usize::try_from(n).ok()?.min(63)]).into_owned();
    let (executable, argv) = if arguments {
        process_args(pid)
            .map(|(executable, argv)| (Some(executable), argv))
            .unwrap_or_default()
    } else {
        Default::default()
    };
    Some(Proc {
        exited: bsd.pbi_status == libc::SZOMB,
        ppid: i64::from(bsd.pbi_ppid),
        // SAFETY: getsid only reads the process's session ID.
        sid: i64::from(unsafe { libc::getsid(pid) }),
        tty: (bsd.e_tdev != u32::MAX && bsd.e_tdev != 0).then_some(i64::from(bsd.e_tdev)),
        birth: (bsd.pbi_start_tvsec, bsd.pbi_start_tvusec),
        pgid: i64::from(bsd.pbi_pgid),
        tpgid: i64::from(bsd.e_tpgid),
        comm,
        executable,
        argv,
        start: bsd.pbi_start_tvsec,
    })
}

#[cfg(target_os = "macos")]
fn all_pids() -> Option<Vec<i64>> {
    let mut pids: Vec<libc::pid_t> = vec![0; 256];
    loop {
        let bytes = libc::c_int::try_from(pids.len() * std::mem::size_of::<libc::pid_t>()).ok()?;
        // SAFETY: the buffer holds `bytes` bytes; proc_listallpids returns a PID count.
        let count =
            usize::try_from(unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) })
                .ok()?;
        if count == 0 {
            return None;
        }
        if count < pids.len() {
            pids.truncate(count);
            return Some(pids.into_iter().filter(|p| *p > 0).map(i64::from).collect());
        }
        if pids.len() >= 65536 {
            return None;
        }
        pids.resize(pids.len() * 2, 0);
    }
}

/// Executable path and arguments of a process of this user: the head of the `KERN_PROCARGS2` block is the
/// argument count, the executable's path, NUL padding, then the arguments.
#[cfg(target_os = "macos")]
fn process_args(pid: libc::c_int) -> Option<(String, Vec<String>)> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // The block is argc, the path, the arguments AND the environment. A buffer smaller than all of it
    // is not filled from the front: the kernel hands back the tail, and the arguments are lost (a
    // session started from an agent with a few KiB of environment looked like no harness at all). So
    // ask how big the block is, then read all of it.
    let mut len = 0usize;
    // SAFETY: a null buffer asks only for the size, written to `len`.
    let sized = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if sized != 0 || len <= 4 || len > (4 << 20) {
        return None;
    }
    let mut buf = vec![0u8; len];
    // SAFETY: `mib` has 3 entries, `buf` holds `len` bytes and the call updates `len` to what it wrote.
    let ok = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if ok != 0 || len <= 4 {
        return None;
    }
    let rest = &buf[4..len];
    let after_path = rest.iter().position(|b| *b == 0)?;
    let args = &rest[after_path..];
    let start = args.iter().position(|b| *b != 0)?;
    let argc = usize::try_from(i32::from_ne_bytes(buf[..4].try_into().ok()?)).ok()?;
    let parts = args[start..]
        .split(|b| *b == 0)
        .take(argc)
        .map(|a| String::from_utf8_lossy(a).into_owned());
    Some((
        String::from_utf8_lossy(&rest[..after_path]).into_owned(),
        parts.collect(),
    ))
}

#[cfg(target_os = "macos")]
fn children(pid: i64) -> Option<Vec<i64>> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let mut pids: Vec<libc::pid_t> = vec![0; 256];
    let bytes = pids.len() * std::mem::size_of::<libc::pid_t>();
    // SAFETY: the buffer holds `bytes` bytes; the call returns how many PIDs it wrote.
    let n = unsafe {
        libc::proc_listchildpids(
            pid,
            pids.as_mut_ptr().cast(),
            libc::c_int::try_from(bytes).unwrap_or(libc::c_int::MAX),
        )
    };
    let n = usize::try_from(n).ok()?;
    if n >= pids.len() {
        return None;
    }
    pids.truncate(n);
    Some(pids.into_iter().filter(|p| *p > 0).map(i64::from).collect())
}

#[cfg(not(target_os = "macos"))]
fn process_info(pid: i64, arguments: bool) -> Option<Proc> {
    let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    static BOOT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let mut p = parse_stat(&raw, *BOOT.get_or_init(boot_time), clock_ticks())?;
    if arguments && let Ok(b) = std::fs::read(format!("/proc/{pid}/cmdline")) {
        p.argv = b
            .split(|c| *c == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        p.executable = std::fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .map(|path| path.to_string_lossy().into_owned());
    }
    Some(p)
}

#[cfg(not(target_os = "macos"))]
fn all_pids() -> Option<Vec<i64>> {
    Some(
        std::fs::read_dir("/proc")
            .ok()?
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .collect(),
    )
}

/// `pid (comm) state ppid pgrp session tty_nr tpgid … starttime …`; comm may hold spaces and
/// parentheses, so the fields are counted from the last `)`.
#[cfg(any(test, not(target_os = "macos")))]
fn parse_stat(raw: &str, boot: u64, ticks: u64) -> Option<Proc> {
    let (head, rest) = raw.rsplit_once(") ")?;
    let comm = head.split_once(" (")?.1.to_string();
    let f: Vec<&str> = rest.split(' ').collect();
    // After the state: ppid (1), pgrp (2), session (3), tty_nr (4), tpgid (5), … starttime (19).
    let pgid = f.get(2)?.parse().ok()?;
    let tpgid = f.get(5)?.parse().ok()?;
    let start = f.get(19)?.parse::<u64>().ok()?;
    Some(Proc {
        exited: f.first() == Some(&"Z"),
        ppid: f.get(1)?.parse().ok()?,
        sid: f.get(3)?.parse().ok()?,
        tty: f.get(4)?.parse::<i64>().ok().filter(|t| *t != 0),
        birth: (0, start),
        pgid,
        tpgid,
        comm,
        executable: None,
        argv: Vec::new(),
        start: boot + start / ticks.max(1),
    })
}

#[cfg(not(target_os = "macos"))]
fn boot_time() -> u64 {
    std::fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("btime ")?.trim().parse().ok())
        })
        .unwrap_or(0)
}

#[cfg(not(target_os = "macos"))]
fn clock_ticks() -> u64 {
    // SAFETY: sysconf only reads a constant.
    u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).unwrap_or(100)
}

#[cfg(not(target_os = "macos"))]
fn children(pid: i64) -> Option<Vec<i64>> {
    std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
        .ok()
        .and_then(|s| s.split_whitespace().map(|p| p.parse().ok()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(comm: &str, args: &[&str]) -> Proc {
        Proc {
            exited: false,
            ppid: 0,
            sid: 0,
            tty: None,
            birth: (0, 0),
            pgid: 1,
            tpgid: 1,
            comm: comm.into(),
            executable: None,
            argv: args.iter().map(|a| (*a).into()).collect(),
            start: 0,
        }
    }

    fn work_in_tree(
        root: i64,
        mut read: impl FnMut(i64) -> Option<Proc>,
        mut children: impl FnMut(i64) -> Option<Vec<i64>>,
    ) -> Result<Vec<(i64, String)>, &'static str> {
        let mut procs = HashMap::new();
        let mut queue = VecDeque::from([(root, 0)]);
        while let Some((pid, parent)) = queue.pop_front() {
            if procs.contains_key(&pid) {
                continue;
            }
            if procs.len() >= 4096 {
                return Err("process tree exceeds inspection limit");
            }
            let mut p = read(pid).ok_or("process details unavailable")?;
            p.ppid = parent;
            procs.insert(pid, p);
            queue.extend(
                children(pid)
                    .ok_or("children unavailable")?
                    .into_iter()
                    .map(|child| (child, pid)),
            );
        }
        work_in_snapshot(root, &procs)
    }

    #[test]
    fn infrastructure_is_named_by_the_program_not_command_text() {
        for args in [
            vec!["python3", "/tools/mcp-server"],
            vec!["python3", "-m", "mcp.server"],
            vec!["node", "/tools/node_repl.mjs"],
            vec!["node", "/tools/codex-code-mode-host.mjs"],
            vec!["SkyComputerUseClient"],
            vec!["codex", "mcp-server"],
            vec!["node", "/tools/node_modules/mcp-server-fixture/index.js"],
            vec!["node", "/home/user/.codex/plugins/tool/server.bundle.mjs"],
            vec!["npx", "-y", "@modelcontextprotocol/server-fixture"],
            vec!["node", "/tools/npm-cli.js", "exec", "mcp-server-fixture"],
            vec!["uvx", "mcp-server-pdf"],
            vec!["npm exec mcp-server-fixture"],
            vec!["node", "--no-warnings", "/tools/mcp-server-fixture.mjs"],
            vec![
                "node",
                "--require",
                "/tools/setup.js",
                "/tools/node_repl.mjs",
            ],
            vec!["node", "--import=/tools/setup.mjs", "/tools/node_repl.mjs"],
            // As the person's harnesses start them (Claude Code 2.1.310, Codex 0.164, OpenCode 2.1.4).
            vec!["npm exec @drawio/mcp@1.6.1   "],
            vec!["npm exec @wonderwhy-er/desktop-commander@latest   "],
            vec!["npm exec tavily-mcp@0.2.22   "],
            vec!["node", "/h/.npm/_npx/b2dbc440/node_modules/.bin/tavily-mcp"],
            vec!["node", "/h/.local/bin/rea", "mcp"],
            vec!["node", "./mcp/server.bundle.mjs"],
            vec!["/tmp/copy/bin/opencode", "serve", "--stdio", "--port", "0"],
        ] {
            assert!(infrastructure(&process(args[0], &args)), "{args:?}");
        }
        for args in [
            vec!["bash", "-c", "echo mcp-server; sleep 600"],
            vec!["python3", "/work/not_mcp_build.py"],
            vec!["sleep", "600"],
            vec!["node", "/work/server.mjs"],
            vec!["node", "/work/server.bundle.mjs"],
            vec!["node", "/tools/npm-cli.js", "exec", "vite"],
            vec!["npx", "vite"],
            vec!["uv", "run", "build.py"],
            vec!["node", "--eval", "mcp-server-fixture"],
            vec!["node", "--no-warnings", "--print", "node_repl.mjs"],
            vec!["npm exec vite"],
            vec!["node", "/work/build.js", "--mcp"],
            vec!["node", "/work/mcp/server.mjs"],
            vec!["node", "./server.mjs"],
            vec!["opencode", "run", "task"],
        ] {
            assert!(!infrastructure(&process(args[0], &args)), "{args:?}");
        }
        assert!(!infrastructure(&process("mcp-server", &["sleep", "600"])));
    }

    #[test]
    fn codex_runtime_mcp_launcher_is_a_helper_but_its_jobs_are_work() {
        let mut helper = process(
            "node",
            &["/opt/codex-runtimes/node/bin/node", "./mcp/launch.mjs"],
        );
        helper.ppid = 10;
        let mut procs = HashMap::from([(10, process("codex", &["codex"])), (20, helper)]);
        assert!(work_in_snapshot(10, &procs).unwrap().is_empty());
        let mut job = process("sleep", &["sleep", "600"]);
        job.ppid = 20;
        procs.insert(30, job);
        assert_eq!(
            work_in_snapshot(10, &procs).unwrap(),
            [(30, "sleep".into())]
        );
        procs.get_mut(&10).unwrap().argv = vec!["bash".into()];
        assert_eq!(work_in_snapshot(10, &procs).unwrap().len(), 2);
    }

    #[test]
    fn a_sleep_guard_requires_its_system_image_and_does_not_hide_descendants() {
        let mut guard = process("caffeinate", &["/usr/bin/caffeinate", "-i"]);
        assert!(!infrastructure(&guard));
        guard.executable = Some("/work/caffeinate".into());
        assert!(!infrastructure(&guard));
        guard.executable = Some("/usr/bin/caffeinate".into());
        assert!(infrastructure(&guard));
        guard.ppid = 10;
        let mut procs = HashMap::from([(10, process("claude", &["claude"])), (20, guard)]);
        assert!(work_in_snapshot(10, &procs).unwrap().is_empty());
        let mut job = process("sleep", &["sleep", "120"]);
        job.ppid = 20;
        procs.insert(30, job);
        assert_eq!(
            work_in_snapshot(10, &procs).unwrap(),
            [(30, "sleep".into())]
        );
    }

    #[test]
    fn orphan_terminal_and_session_peers_count_without_ancestry() {
        let mut top = process("claude", &["claude"]);
        top.tty = Some(42);
        top.sid = 10;
        let mut tty_peer = process("sleep", &["sleep", "600"]);
        tty_peer.ppid = 1;
        tty_peer.tty = Some(42);
        let mut session_peer = process("sleep", &["sleep", "600"]);
        session_peer.sid = 10;
        let unrelated = process("sleep", &["sleep", "600"]);
        let procs = HashMap::from([
            (10, top),
            (20, tty_peer),
            (30, session_peer),
            (40, unrelated),
        ]);
        assert_eq!(
            work_in_snapshot(10, &procs).unwrap(),
            vec![(20, "sleep".into()), (30, "sleep".into())]
        );
    }

    #[test]
    fn hermes_tui_renderer_belongs_to_its_launcher_but_its_jobs_do_not() {
        let procs = HashMap::from([
            (1, process("hermes", &["hermes", "chat", "--tui"])),
            (
                2,
                process(
                    "node",
                    &["node", "--expose-gc", "/opt/hermes/ui-tui/dist/entry.js"],
                ),
            ),
            (3, process("node", &["node", "/work/watch.mjs"])),
            (4, process("node", &["node", "/opt/another/entry.js"])),
        ]);
        let children = HashMap::from([(1, vec![2, 4]), (2, vec![3])]);
        let work = work_in_tree(
            1,
            |pid| procs.get(&pid).cloned(),
            |pid| Some(children.get(&pid).cloned().unwrap_or_default()),
        )
        .unwrap();
        assert_eq!(work, vec![(3, "node".into()), (4, "node".into())]);
        let mut unrelated = procs.clone();
        unrelated.insert(1, process("claude", &["claude"]));
        assert!(
            work_in_tree(
                1,
                |pid| unrelated.get(&pid).cloned(),
                |pid| Some(children.get(&pid).cloned().unwrap_or_default())
            )
            .unwrap()
            .iter()
            .any(|(pid, _)| *pid == 2)
        );
    }
    #[test]
    fn a_helper_requires_a_harness_parent_chain() {
        let mut top = process("bash", &["bash"]);
        top.tty = Some(42);
        let mut helper = process("node", &["node", "mcp-server.mjs"]);
        helper.ppid = 10;
        let mut orphan_helper = helper.clone();
        orphan_helper.ppid = 1;
        orphan_helper.tty = Some(42);
        let mut procs = HashMap::from([(10, top), (20, helper), (30, orphan_helper)]);
        assert_eq!(work_in_snapshot(10, &procs).unwrap().len(), 2);
        procs.insert(10, process("claude", &["claude"]));
        procs.get_mut(&10).unwrap().tty = Some(42);
        assert_eq!(
            work_in_snapshot(10, &procs).unwrap(),
            vec![(30, "node".into())]
        );
    }

    #[test]
    fn capture_helper_belongs_to_its_harness() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().canonicalize().unwrap().join("memorix-capture");
        std::fs::write(&path, "helper").unwrap();
        let mut helper = process("memorix-capture", &[path.to_str().unwrap()]);
        helper.executable = Some(path.to_str().unwrap().into());
        helper.ppid = 10;
        let procs = HashMap::from([(10, process("claude", &["claude"])), (20, helper)]);
        assert!(
            classify_work(10, &procs, &[path.to_str().unwrap().into()])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn explicit_helpers_require_ancestry_and_cannot_hide_running_commands() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().canonicalize().unwrap().join("capture-watch");
        std::fs::write(&path, "helper").unwrap();
        let mut helper = process("sh", &["sh", path.to_str().unwrap()]);
        helper.executable = Some("/bin/sh".into());
        helper.ppid = 10;
        let mut job = process("bash", &["/bin/bash", "-lc", "sleep 600 & wait"]);
        job.executable = Some("/bin/bash".into());
        job.ppid = 20;
        let mut hidden = helper.clone();
        hidden.ppid = 30;
        let mut orphan = hidden.clone();
        orphan.ppid = 1;
        orphan.tty = Some(42);
        let mut top = process("claude", &["claude"]);
        top.tty = Some(42);
        let procs = HashMap::from([
            (10, top),
            (20, helper),
            (30, job),
            (40, hidden),
            (50, orphan),
        ]);
        let helpers = vec![
            path.to_str().unwrap().into(),
            std::fs::canonicalize("/bin/bash")
                .unwrap()
                .to_str()
                .unwrap()
                .into(),
        ];
        let work = classify_work(10, &procs, &helpers).unwrap();
        assert_eq!(
            work.iter().map(|w| (w.pid, w.reason)).collect::<Vec<_>>(),
            [
                (30, "running_command"),
                (40, "parent_is_other_work"),
                (50, "no_harness_parent_chain")
            ]
        );
        let work = classify_work(10, &procs, &[]).unwrap();
        assert_eq!(work[0].path.as_deref(), path.to_str());
        assert!(work[0].allowlist_path.is_none());
    }

    #[test]
    fn exec_replaced_commands_are_work_until_explicitly_named() {
        let mut job = process("sleep", &["sleep", "600"]);
        job.executable = Some("/bin/sleep".into());
        job.ppid = 10;
        let procs = HashMap::from([(10, process("claude", &["claude"])), (20, job)]);
        let path = std::fs::canonicalize("/bin/sleep")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let work = classify_work(10, &procs, &[]).unwrap();
        assert_eq!(work[0].reason, "helper_provenance_unconfirmed");
        assert_eq!(work[0].allowlist_path.as_deref(), Some(path.as_str()));
        assert!(classify_work(10, &procs, &[path]).unwrap().is_empty());
    }

    #[test]
    fn operator_paths_resolve_symlinks_and_refuse_deleted_or_missing_images() {
        let mut p = process("sleep", &["memorix-capture", "600"]);
        p.executable = Some("/bin/sleep".into());
        let target = std::fs::canonicalize("/bin/sleep")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let d = tempfile::tempdir().unwrap();
        let alias = d.path().join("memorix-capture");
        std::os::unix::fs::symlink("/bin/sleep", &alias).unwrap();
        p.executable = Some(alias.to_str().unwrap().into());
        assert_eq!(helper_path(&p), Some(target.clone()));
        p.executable = Some(format!("{target} (deleted)"));
        p.ppid = 10;
        let procs = HashMap::from([(10, process("claude", &["claude"])), (20, p.clone())]);
        let work = classify_work(10, &procs, &[target]).unwrap();
        assert_eq!(work[0].reason, "executable_deleted");
        assert!(work[0].allowlist_path.is_none());
        p.executable = None;
        assert!(helper_path(&p).is_none());
        p.executable = Some("Cargo.toml".into());
        assert!(helper_path(&p).is_none());
        let procs = HashMap::from([(10, process("claude", &["claude"])), (20, p)]);
        let work = classify_work(
            10,
            &procs,
            &[std::fs::canonicalize("Cargo.toml")
                .unwrap()
                .to_str()
                .unwrap()
                .into()],
        )
        .unwrap();
        assert_eq!(work[0].reason, "executable_path_relative");
        assert!(work[0].allowlist_path.is_none());
    }

    #[test]
    fn nested_harnesses_and_shells_have_no_allowlist_suggestion() {
        for args in [vec!["claude"], vec!["bash", "-c", "sleep 600"]] {
            let mut p = process(args[0], &args);
            p.executable = Some("/bin/bash".into());
            p.ppid = 10;
            let procs = HashMap::from([(10, process("claude", &["claude"])), (20, p)]);
            assert!(
                classify_work(10, &procs, &[]).unwrap()[0]
                    .allowlist_path
                    .is_none()
            );
        }
    }

    #[test]
    fn jobs_below_helpers_and_nested_harnesses_are_still_work() {
        let procs = std::collections::HashMap::from([
            (1, process("node", &["node", "codex.js"])),
            (2, process("codex", &["codex"])),
            (3, process("python", &["python", "mcp-server"])),
            (4, process("node", &["node", "node_repl.mjs"])),
            (5, process("sleep", &["sleep", "600"])),
            (
                6,
                process("bash", &["bash", "-c", "while :; do sleep 600; done"]),
            ),
            (7, process("claude", &["claude"])),
        ]);
        let children =
            std::collections::HashMap::from([(1, vec![2]), (2, vec![3, 4, 7]), (4, vec![5, 6])]);
        let mut work = work_in_tree(
            1,
            |id| procs.get(&id).cloned(),
            |id| Some(children.get(&id).cloned().unwrap_or_default()),
        )
        .unwrap();
        work.sort();
        assert_eq!(
            work,
            vec![
                (5, "sleep".into()),
                (6, "bash".into()),
                (7, "claude".into())
            ]
        );
    }

    #[test]
    fn a_background_harness_in_a_generic_shell_is_other_work() {
        let work = work_in_tree(
            1,
            |id| {
                Some(if id == 1 {
                    process("bash", &["bash", "plain"])
                } else {
                    process("claude", &["claude"])
                })
            },
            |id| Some(if id == 1 { vec![2] } else { vec![] }),
        )
        .unwrap();
        assert_eq!(work, vec![(2, "claude".into())]);
    }

    #[test]
    fn missing_or_unbounded_process_evidence_is_unknown() {
        assert!(work_in_tree(1, |_| None, |_| Some(vec![])).is_err());
        assert!(work_in_tree(1, |_| Some(process("claude", &["claude"])), |_| None).is_err());
        assert!(
            work_in_tree(
                1,
                |_| Some(process("sleep", &["sleep"])),
                |id| Some(vec![id + 1])
            )
            .unwrap_err()
            .contains("limit")
        );
    }

    #[test]
    fn a_proc_stat_line_is_read_from_the_last_parenthesis() {
        let raw = "4242 (my (odd) name) S 4000 4242 4000 34816 4242 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1500 0 0";
        let p = parse_stat(raw, 1000, 100).unwrap();
        assert_eq!(
            (p.pgid, p.tpgid, p.comm.as_str(), p.start),
            (4242, 4242, "my (odd) name", 1015)
        );
        assert_eq!(
            parse_stat(&raw.replace("34816", "-123"), 1000, 100)
                .unwrap()
                .tty,
            Some(-123)
        );
    }

    #[test]
    fn a_harness_is_known_by_its_image_its_name_or_the_script_an_interpreter_runs() {
        let p = |comm: &str, a0: &str, a1: &str| process(comm, &[a0, a1]);
        assert_eq!(harness_of_proc(&p("2.1.308", "claude", "")), Some("claude"));
        assert_eq!(harness_of_proc(&p("claude", "", "")), Some("claude"));
        assert_eq!(
            harness_of_proc(&p("node", "node", "/usr/lib/bin/codex")),
            Some("codex")
        );
        assert_eq!(
            harness_of_proc(&p("python3.12", "python3.12", "/x/opencode")),
            Some("opencode")
        );
        assert_eq!(
            harness_of_proc(&p("vim", "vim", "/x/claude")),
            None,
            "an editor opening a file is not it"
        );
        assert_eq!(harness_of_proc(&p("bash", "bash", "-l")), None);
        // Hermes's launcher runs its bootstrap as `python3 -I -c <code> <args>`.
        let code = "import os, re, sys\nsys.path.insert(0, '/opt/hermes')\nfrom hermes_cli.main import main\nsys.exit(main())\n";
        let hermes = |args: &[&str]| {
            process(
                "python3.14",
                &[&["/opt/py/bin/python3", "-I", "-c", code], args].concat(),
            )
        };
        assert_eq!(harness_of_proc(&hermes(&["chat"])), Some("hermes"));
        assert_eq!(harness_argv(&hermes(&[])), Some("hermes"));
        assert_eq!(harness_of_proc(&hermes(&["--run-module", "x"])), None);
        assert_eq!(
            harness_of_proc(&process("python3", &["python3", "-I", "-c", "print(1)"])),
            None
        );
    }

    #[test]
    fn agent_on_waits_above_one_primary_harness_without_becoming_a_caller() {
        for kind in ["claude", "codex"] {
            let mut top = process(
                "Python",
                &[
                    "python3",
                    "-P",
                    "-m",
                    "agent_on",
                    "launch",
                    "--harness",
                    kind,
                    "route",
                ],
            );
            top.pgid = 10;
            top.tpgid = 10;
            let mut child = process(kind, &[kind]);
            child.ppid = 10;
            child.pgid = 10;
            let mut helper = process("node", &["node", "mcp-server.mjs"]);
            helper.ppid = 20;
            let mut procs = HashMap::from([(10, top), (20, child), (30, helper)]);
            assert_eq!(agent_on_launcher(&procs[&10]), Some(kind));
            assert_eq!(harness_of_proc(&procs[&10]), None);
            assert!(work_in_snapshot(10, &procs).unwrap().is_empty());
            assert!(matches!(
                caller_in(10, &[10], 30, |pid| procs.get(&pid).cloned()),
                Some(Caller::Session)
            ));
            let mut nested = process("codex", &["codex", "exec"]);
            nested.ppid = 20;
            nested.pgid = 10;
            procs.insert(40, nested);
            assert!(matches!(
                caller_in(10, &[10], 40, |pid| procs.get(&pid).cloned()),
                Some(Caller::Child(_))
            ));
            assert_eq!(
                work_in_snapshot(10, &procs).unwrap(),
                vec![(40, "codex".into())]
            );
            procs.get_mut(&20).unwrap().argv = vec!["sleep".into(), "600".into()];
            assert!(!work_in_snapshot(10, &procs).unwrap().is_empty());
        }
        assert_eq!(
            agent_on_launcher(&process(
                "python3",
                &["python3", "-m", "unknown", "launch", "route"]
            )),
            None
        );
    }

    #[test]
    fn nested_identity_stops_at_the_run_and_plain_commands_keep_its_identity() {
        let read = |pid| {
            let (ppid, comm) = match pid {
                10 => (1, "claude"),
                20 => (10, "codex"),
                30 => (20, "bash"),
                40 => (30, "opencode"),
                50 => (40, "pctl"),
                _ => return None,
            };
            Some(Proc {
                ppid,
                ..process(comm, &[])
            })
        };
        assert!(
            matches!(caller_in(20, &[20], 30, read), Some(Caller::Session)),
            "the harness above the run does not count"
        );
        assert!(
            matches!(caller_in(20, &[20], 20, read), Some(Caller::Session)),
            "the run itself is not a child"
        );
        let Some(Caller::Child(child)) = caller_in(20, &[20], 50, read) else {
            panic!("nested harness not found")
        };
        assert_eq!((child.program, child.pid), ("opencode", 40));
        assert!(
            caller_in(99, &[20], 50, read).is_none(),
            "an unrelated run does not supply identity"
        );
    }

    #[test]
    fn an_opencode_private_server_is_part_of_its_harness() {
        let read = |pid| {
            let (ppid, comm, arg) = match pid {
                20 => (1, "opencode", "--standalone"),
                30 => (20, "opencode", "serve"),
                40 => (30, "bash", ""),
                50 => (40, "pctl", ""),
                60 => (40, "opencode", "run"),
                70 => (60, "opencode", "serve"),
                80 => (70, "pctl", ""),
                90 => (1, "claude", ""),
                100 => (90, "opencode", "serve"),
                110 => (100, "pctl", ""),
                _ => return None,
            };
            Some(Proc {
                ppid,
                pgid: pid,
                tpgid: pid,
                ..process(comm, &[comm, arg])
            })
        };
        assert!(matches!(
            caller_in(20, &[20], 50, read),
            Some(Caller::Session)
        ));
        let Some(Caller::Child(child)) = caller_in(20, &[20], 80, read) else {
            panic!("a nested OpenCode run still needs child identity")
        };
        assert_eq!((child.program, child.pid), ("opencode", 60));
        let Some(Caller::Child(child)) = caller_in(90, &[90], 110, read) else {
            panic!("an independently nested server is still a child")
        };
        assert_eq!((child.program, child.pid), ("opencode", 100));
    }

    #[test]
    fn detached_gateway_preserves_nested_harness_evidence() {
        for program in [None, Some("claude"), Some("codex"), Some("hermes")] {
            let read = |pid| {
                let (parent, name, args): (_, _, &[&str]) = match pid {
                    10 => (1, "hermes", &["hermes", "gateway", "run"]),
                    20 => (10, "bash", &["bash", "-c", "tool command"]),
                    30 => (20, program.unwrap_or("bash"), &[]),
                    40 => (30, "pctl", &[]),
                    _ => return None,
                };
                Some(Proc {
                    ppid: parent,
                    ..process(name, args)
                })
            };
            let Some(Caller::Detached(detached)) = caller_in(99, &[99], 40, read) else {
                panic!("a gateway caller must reach the reaper")
            };
            assert_eq!(
                detached.child.map(|child| (child.program, child.pid)),
                program.map(|program| (program, 30))
            );
            assert!(detached.gateway);
        }
        let read = |pid| {
            let (parent, name) = match pid {
                10 => (1, "python3"),
                20 => (10, "claude"),
                30 => (20, "pctl"),
                _ => return None,
            };
            Some(Proc {
                ppid: parent,
                ..process(name, &[])
            })
        };
        let Some(Caller::Detached(detached)) = caller_in(99, &[99], 30, read) else {
            panic!("missing caller")
        };
        assert_eq!(detached.child.unwrap().program, "claude");
        assert!(!detached.gateway);
        assert!(caller_in(99, &[20, 99], 30, read).is_none());
    }

    #[test]
    fn detached_gateway_requires_the_observed_transport_in_the_live_python_shape() {
        let boot = "import sys\nfrom hermes_cli.main import main\nsys.exit(main())\n";
        for gateway in [true, false] {
            let read = |pid| {
                let (parent, args): (_, Vec<&str>) = match pid {
                    10 => (
                        1,
                        vec![
                            "python3",
                            "-I",
                            "-c",
                            boot,
                            "--run-module",
                            "hermes_cli.stderr_timestamp",
                            "--",
                            "hermes",
                            "gateway",
                            "run",
                            "--external-supervisor",
                        ],
                    ),
                    20 if gateway => (
                        10,
                        vec![
                            "python3",
                            "-I",
                            "-c",
                            boot,
                            "gateway",
                            "run",
                            "--external-supervisor",
                        ],
                    ),
                    20 => (1, vec!["python3", "helper.py"]),
                    30 => (20, vec!["bash", "-c", "tool command"]),
                    40 => (30, vec!["pctl", "session", "whoami"]),
                    _ => return None,
                };
                Some(Proc {
                    ppid: parent,
                    ..process(args[0], &args)
                })
            };
            let Some(Caller::Detached(detached)) = caller_in(99, &[99], 40, read) else {
                panic!("gateway and helper both reach the reaper")
            };
            assert_eq!(detached.gateway, gateway);
            assert!(detached.child.is_none());
        }
    }

    #[test]
    fn an_orphan_can_report_but_cannot_cross_another_registered_run() {
        let read = |pid| {
            Some(Proc {
                ppid: match pid {
                    30 => 20,
                    20 => 1,
                    _ => return None,
                },
                pgid: 20,
                tpgid: 20,
                ..process(if pid == 20 { "python3" } else { "pctl" }, &[])
            })
        };
        let Some(Caller::Detached(p)) = caller_in(99, &[99], 30, read) else {
            panic!("orphaned runner not found")
        };
        assert_eq!((p.program.as_str(), p.pid), ("python3", 20));
        assert!(caller_in(99, &[20, 99], 30, read).is_none());
        assert!(caller_in(99, &[99], 31, read).is_none());
        for reaper in ["systemd", "launchd", "init"] {
            let under_reaper = |pid| match pid {
                20 => {
                    let mut p = read(pid)?;
                    p.ppid = 10;
                    Some(p)
                }
                10 => {
                    let mut p = read(20)?;
                    p.comm = reaper.into();
                    Some(p)
                }
                _ => read(pid),
            };
            let Some(Caller::Detached(p)) = caller_in(99, &[99], 30, under_reaper) else {
                panic!("runner under {reaper} not found")
            };
            assert_eq!((p.program.as_str(), p.pid), ("python3", 20), "{reaper}");
        }
    }

    #[test]
    fn only_known_harnesses_are_known_by_name() {
        assert_eq!(harness_of("claude"), Some("claude"));
        assert_eq!(harness_of("codex"), Some("codex"));
        assert_eq!(harness_of("opencode"), Some("opencode"));
        assert_eq!(harness_of("hermes"), Some("hermes"));
        assert_eq!(harness_of("qwen"), Some("qwen"));
        assert_eq!(harness_of("/home/user/.local/bin/claude"), Some("claude"));
        for other in ["bash", "node", "2.1.308", "claude-code", ""] {
            assert_eq!(harness_of(other), None, "{other}");
        }
    }

    /// A session started from an agent has a large environment; the arguments must still be read. (A
    /// platform binary such as /bin/sleep never shows its environment, so the child is a python.)
    #[cfg(target_os = "macos")]
    #[test]
    fn the_arguments_are_read_whatever_the_size_of_the_environment() {
        for kb in [0, 3, 16, 200] {
            let Ok(mut child) = crate::child_command("python3")
                .args(["-c", "import time; time.sleep(30)", "MARK"])
                .env("PCTL_BIG", "x".repeat(kb * 1024))
                .spawn()
            else {
                return;
            };
            let mut got = None;
            for _ in 0..100 {
                got = process_args(child.id() as libc::c_int).map(|(_, argv)| argv);
                if got.as_ref().is_some_and(|a| a[0].starts_with("python")) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
            let got = got.unwrap_or_default();
            assert!(
                got[0].starts_with("python") && got[1] == "-c",
                "{kb} KiB of environment: {got:?}"
            );
        }
    }
}
