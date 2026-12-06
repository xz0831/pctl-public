//! Starting a harness on Herdr without typing.
//!
//! PCTL never types a launch command into a shell: a person's draft there, or a server restart in
//! between, would turn it into text nobody submitted. Instead Herdr's `[terminal] default_shell` is
//! PCTL's compiled launch supervisor (installed by `pctl herdr shell install`), and every start
//! creates its pane (`tab.create`, `pane.split` or `workspace.create`) with `PCTL_LAUNCH` naming a
//! one-time ticket: a 0600 file under PCTL's state holding the argv. The launch shell hands the
//! ticket to `pctl herdr launch-argv`, which claims and deletes it and prints a JSON array. The
//! compiled supervisor execs that argv in a foreground child and returns to the person's shell.
//! The create is one request, written only to the caller's server lifetime (`Client::call_at`). A
//! pane Herdr respawns after a restart has no `PCTL_LAUNCH`, so it never launches by itself.
pub mod shell;

use super::client::{ApiError, Client, Server, lifetime_changed};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    io::Write as _,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// The launch shell, with `@PCTL@` and `@SHELL@` filled in at install.
const SCRIPT: &str = include_str!("launch-shell.sh");
/// The second line of every launch shell this PCTL accepts.
const MARKER: &str = "# pctl-herdr-shell 2";
/// A ticket older than this is refused and swept: its create never produced a pane in time.
const TICKET_TTL: Duration = Duration::from_secs(60);
/// How long `pctl herdr launch` may take before it gives up (the launch shell stops waiting at 5 s).
const RESOLVE_DEADLINE: Duration = Duration::from_secs(4);
/// The environment variable that carries the ticket into the new pane.
pub const VARIABLE: &str = "PCTL_LAUNCH";

/// What a start creates: the pane comes up running the harness.
pub enum Create<'a> {
    /// A new tab in a workspace.
    Tab {
        workspace: &'a str,
        label: &'a str,
        cwd: &'a Path,
        focus: bool,
    },
    /// A new pane to the right of `target`, without focus.
    Split { target: &'a str, cwd: &'a Path },
    /// A new workspace; its first tab's root pane runs the harness.
    Workspace {
        label: &'a str,
        cwd: &'a Path,
        focus: bool,
    },
}

/// One start of an admitted harness: writes the ticket for its argv, then makes the one create
/// request carrying it, only to `server`. The only way PCTL creates a harness pane on Herdr. Returns Herdr's answer to the create. On a refusal from Herdr, or another lifetime
/// (nothing was sent), the ticket is deleted; on a dropped or unanswered connection it is left to
/// expire, since the pane may exist and claim it.
///
/// `codex_pane`: the index of the argv word that carries Codex's pane override; the launch fills
/// it from the new pane's `HERDR_PANE_ID`, which exists only once the pane does.
pub fn start(
    client: &Client,
    server: &Server,
    create: Create<'_>,
    admitted: &super::claim::Admitted,
    codex_pane: Option<usize>,
) -> Result<Value> {
    ensure_ready(client)?;
    let ticket = write_ticket(admitted.argv(), codex_pane)?;
    let env = json!({ VARIABLE: ticket.to_string_lossy() });
    let (method, params) = match create {
        Create::Tab {
            workspace,
            label,
            cwd,
            focus,
        } => (
            "tab.create",
            json!({"workspace_id":workspace,"label":label,"cwd":cwd,"focus":focus,"env":env}),
        ),
        Create::Split { target, cwd } => (
            "pane.split",
            json!({"target_pane_id":target,"direction":"right","focus":false,"cwd":cwd,"env":env}),
        ),
        Create::Workspace { label, cwd, focus } => (
            "workspace.create",
            json!({"label":label,"cwd":cwd,"focus":focus,"env":env}),
        ),
    };
    let created = client.call_at(server, method, params, Duration::from_secs(15));
    if let Err(e) = &created
        && (e.downcast_ref::<ApiError>().is_some() || lifetime_changed(e))
    {
        let _ = std::fs::remove_file(&ticket);
    }
    created
}

/// How a start's harness came up in its pane.
#[derive(Debug, PartialEq, Eq)]
pub enum Came {
    /// Herdr detects the harness in the pane, on the terminal the create made.
    Up,
    /// The launch shell fell back to the person's shell: the harness never ran or already ended.
    Fell,
    /// Neither shown by the deadline: whether the harness runs is not known.
    Unknown,
}

/// Waits, reading only `server`, until the harness `kind` that `start` launched in `pane`
/// (`terminal`) is detected, or the launch shell has become a lone shell, or `deadline`. Only
/// positive evidence decides: a lone shell Herdr reports without argv or cmdline (as it does early
/// in a start) proves nothing, and the wait goes on.
pub fn came_up(
    client: &Client,
    server: &Server,
    pane: &str,
    terminal: &str,
    kind: &str,
    deadline: std::time::Instant,
) -> Result<Came> {
    let wrapper = herdr_config(client)
        .and_then(|c| default_shell(&c))
        .ok()
        .flatten();
    loop {
        // `pane.get`, not `agent.get`: a pane with no agent yet is not an agent target.
        let current = client.rpc_at(server, "pane.get", json!({"pane_id":pane}))?;
        let current = &current["pane"];
        ensure!(
            current["terminal_id"] == terminal,
            "the new pane {pane} changed terminal before its harness appeared; inspect it"
        );
        if current["agent"] == kind || current["agent"]["agent"] == kind {
            return Ok(Came::Up);
        }
        let info = client.rpc_at(server, "pane.process_info", json!({"pane_id":pane}))?;
        let info = &info["process_info"];
        let front = info["foreground_processes"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        // The words the process runs, when Herdr reports them.
        let command = |p: &Value| -> Option<String> {
            p["cmdline"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| {
                    p["argv"].as_array().map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                })
                .filter(|c| !c.is_empty())
        };
        // The pane's own shell alone in front, running something that is not the launch shell:
        // it fell back.
        let shell = info["shell_pid"].as_u64().filter(|pid| *pid > 0);
        if shell.is_some()
            && info["foreground_process_group_id"].as_u64() == shell
            && front.len() == 1
            && front[0]["pid"].as_u64() == shell
            && let (Some(running), Some(wrapper)) = (command(&front[0]), wrapper.as_deref())
            && !running.contains(wrapper)
        {
            return Ok(Came::Fell);
        }
        if std::time::Instant::now() >= deadline {
            return Ok(Came::Unknown);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The Codex override that gives its tool shells the pane's identity.
pub(super) fn codex_pane_override(pane: &str) -> Result<String> {
    Ok(format!(
        "shell_environment_policy.set.HERDR_PANE_ID={}",
        serde_json::to_string(pane)?
    ))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn tickets() -> Result<PathBuf> {
    Ok(super::roster::path()?
        .parent()
        .context("POH directory")?
        .join("herdr-launch"))
}

/// A private directory owned by the caller.
fn private_dir(dir: &Path) -> Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => {
            if let Some(parent) = dir.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(dir)
                .or_else(|again| {
                    if again.kind() == std::io::ErrorKind::AlreadyExists {
                        Ok(())
                    } else {
                        Err(again)
                    }
                })
                .with_context(|| format!("{}: {e}", dir.display()))?;
        }
    }
    let meta = std::fs::symlink_metadata(dir)?;
    // SAFETY: getuid has no preconditions and only reads this process's identity.
    let uid = unsafe { libc::getuid() };
    ensure!(
        meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0,
        "{} must be a private directory of this user",
        dir.display()
    );
    Ok(())
}

fn write_ticket(argv: &[String], codex_pane: Option<usize>) -> Result<PathBuf> {
    ensure!(!argv.is_empty(), "empty launch argv");
    ensure!(
        argv.iter().all(|a| !a.contains('\0')),
        "launch argv contains NUL"
    );
    ensure!(
        codex_pane.is_none_or(|i| i < argv.len()),
        "launch pane word out of range"
    );
    // Resolve once in the caller's environment, before a pane can supply a different PATH.
    let mut argv = argv.to_vec();
    let executable = Path::new(&argv[0]);
    let executable = if executable.is_absolute() {
        executable.to_path_buf()
    } else if argv[0].contains('/') {
        std::env::current_dir()?.join(executable)
    } else {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join(executable))
            .find(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0))
            .with_context(|| format!("launch executable {} is missing", argv[0]))?
    };
    // Multicall executables use their invoked name. Keep the selected symlink filename.
    let executable = if executable.is_absolute() {
        executable
    } else {
        std::env::current_dir()?.join(executable)
    };
    argv[0] = executable
        .to_str()
        .context("executable path is not UTF-8")?
        .to_owned();
    let dir = tickets()?;
    private_dir(&dir)?;
    sweep(&dir);
    let id = uuid::Uuid::new_v4().simple().to_string();
    let path = dir.join(&id);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("launch ticket {}", path.display()))?;
    file.write_all(&serde_json::to_vec(
        &json!({"argv":argv,"codex_pane":codex_pane,"t":now_secs()}),
    )?)?;
    file.sync_all()?;
    Ok(path)
}

/// Removes tickets and claimed leftovers older than `TICKET_TTL`.
fn sweep(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|m| m.elapsed().ok())
            .is_some_and(|age| age > TICKET_TTL);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// `pctl herdr launch TICKET`, run by the launch shell: claims the ticket (one rename, so only one
/// claimant ever reads it), deletes it, and prints its argv as shell words. Exit 0 with the words,
/// or non-zero and nothing: the launch shell then becomes the person's shell.
pub fn resolve(ticket: &str) -> i32 {
    // Bounded: a slow file system never holds the pane past the deadline.
    std::thread::spawn(|| {
        std::thread::sleep(RESOLVE_DEADLINE);
        std::process::exit(4);
    });
    match words(ticket) {
        Ok(words) => {
            let mut out = std::io::stdout().lock();
            if writeln!(out, "{words}").and_then(|()| out.flush()).is_ok() {
                0
            } else {
                1
            }
        }
        Err(e) => {
            eprintln!("pctl herdr launch: {e:#}");
            3
        }
    }
}

fn ticket_argv(ticket: &str) -> Result<Vec<String>> {
    let path = Path::new(ticket);
    let dir = path.parent().context("ticket directory")?;
    let id = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("ticket name")?;
    ensure!(
        path.is_absolute()
            && dir.file_name().is_some_and(|n| n == "herdr-launch")
            && id.len() == 32
            && id.bytes().all(|c| c.is_ascii_hexdigit()),
        "not a launch ticket"
    );
    // SAFETY: getuid has no preconditions and only reads this process's identity.
    let uid = unsafe { libc::getuid() };
    let dir_meta = std::fs::symlink_metadata(dir)?;
    ensure!(
        dir_meta.is_dir() && dir_meta.uid() == uid && dir_meta.mode() & 0o077 == 0,
        "ticket directory is not private"
    );
    let claimed = dir.join(format!("{id}.claimed-{}", std::process::id()));
    std::fs::rename(path, &claimed).context("unknown or used ticket")?;
    let read = (|| -> Result<Vec<u8>> {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&claimed)?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.uid() == uid && meta.mode() & 0o777 == 0o600,
            "ticket is not a private 0600 file"
        );
        let age = meta.modified()?.elapsed().unwrap_or_default();
        ensure!(age <= TICKET_TTL, "ticket expired");
        std::fs::remove_file(&claimed)?;
        use std::io::Read;
        let mut bytes = Vec::new();
        std::io::Read::by_ref(&mut file)
            .take(1024 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 1024 * 1024, "ticket too large");
        Ok(bytes)
    })();
    let _ = std::fs::remove_file(&claimed);
    let record: Value = serde_json::from_slice(&read?)?;
    let mut argv: Vec<String> =
        serde_json::from_value(record["argv"].clone()).context("ticket argv")?;
    ensure!(!argv.is_empty(), "empty ticket argv");
    if let Some(i) = record["codex_pane"].as_u64() {
        let pane = std::env::var("HERDR_PANE_ID").context("HERDR_PANE_ID is unset")?;
        let i = usize::try_from(i)?;
        ensure!(i < argv.len(), "ticket pane word out of range");
        argv[i] = codex_pane_override(&pane)?;
    }
    Ok(argv)
}

fn words(ticket: &str) -> Result<String> {
    Ok(ticket_argv(ticket)?
        .iter()
        .map(|a| sh_quote(a))
        .collect::<Vec<_>>()
        .join(" "))
}

/// Array protocol used only by the compiled launch supervisor.
pub fn resolve_argv(ticket: &str) -> i32 {
    match ticket_argv(ticket).and_then(|a| Ok(serde_json::to_string(&a)?)) {
        Ok(json) => {
            println!("{json}");
            0
        }
        Err(e) => {
            eprintln!("pctl herdr launch-argv: {e:#}");
            3
        }
    }
}

pub(super) fn sh_quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// Herdr's config file for the server `client` talks to.
fn herdr_config(client: &Client) -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("HERDR_CONFIG_PATH").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    Ok(client.cli_config_home()?.join("herdr").join("config.toml"))
}

/// `[terminal] default_shell` of a Herdr config, when set.
fn default_shell(config: &Path) -> Result<Option<String>> {
    let text = match std::fs::read_to_string(config) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", config.display())),
    };
    let mut terminal = false;
    let mut found = None;
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.starts_with('[') {
            terminal = super::keys::header(line).is_ok_and(|name| name == "terminal");
            continue;
        }
        if terminal
            && line
                .split_once('=')
                .is_some_and(|(k, _)| k.trim() == "default_shell")
        {
            let (_, value) = super::keys::field(line)
                .with_context(|| format!("{} line {}", config.display(), n + 1))?;
            found = Some(value);
        }
    }
    Ok(found.filter(|v| !v.is_empty()))
}

/// Whether Herdr resumes harnesses by itself after a restart (`[session] resume_agents_on_restore`;
/// on when unset or unreadable, the cautious answer).
pub fn native_resume(client: &Client) -> bool {
    let Ok(text) = herdr_config(client).and_then(|c| Ok(std::fs::read_to_string(c)?)) else {
        return true;
    };
    let mut session = false;
    let mut on = true;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            session = super::keys::header(line).is_ok_and(|name| name == "session");
            continue;
        }
        if let Some((key, value)) = line.split_once('=')
            && session
            && key.trim() == "resume_agents_on_restore"
        {
            on = value.split('#').next().unwrap_or("").trim() != "false";
        }
    }
    on
}

/// Why `shell` is not a working launch shell of this PCTL, or None.
fn shell_problem(shell: Option<&str>) -> Option<String> {
    let Some(shell) = shell else {
        return Some("not set".into());
    };
    let Ok(text) = std::fs::read_to_string(shell) else {
        return Some(format!("{shell}, which cannot be read"));
    };
    if text.lines().nth(1) != Some(MARKER) {
        return Some(if text.contains("pctl-herdr-shell") {
            format!("{shell}, an older PCTL launch shell")
        } else {
            format!("{shell}, not PCTL's launch shell")
        });
    }
    let pctl = text
        .lines()
        .find_map(|l| l.strip_prefix("pctl="))
        .map(unquote);
    for (name, value) in [
        ("pctl", pctl),
        (
            "runner",
            text.lines()
                .find_map(|l| l.strip_prefix("runner="))
                .map(unquote),
        ),
    ] {
        match value {
            Some(p)
                if Path::new(&p).is_absolute()
                    && std::fs::metadata(&p)
                        .is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0) =>
            {
                if name == "runner"
                    && !std::env::current_exe()
                        .ok()
                        .is_some_and(|own| same_binary(&own, Path::new(&p)).unwrap_or(false))
                {
                    return Some(format!(
                        "{shell}, whose runner {p} differs from this PCTL; reinstall the launch shell"
                    ));
                }
            }
            Some(p) => {
                return Some(format!(
                    "{shell}, whose {name} {p} is missing or not executable"
                ));
            }
            None => return Some(format!("{shell}, which names no {name}")),
        }
    }
    None
}

fn same_binary(left: &Path, right: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let mut left = std::fs::File::open(left)?;
    let mut right = std::fs::File::open(right)?;
    if left.metadata()?.len() != right.metadata()?.len() {
        return Ok(false);
    }
    let mut a = [0; 64 * 1024];
    let mut b = [0; 64 * 1024];
    loop {
        let n = left.read(&mut a)?;
        right.read_exact(&mut b[..n])?;
        if a[..n] != b[..n] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(true);
        }
    }
}

fn unquote(word: &str) -> String {
    word.strip_prefix('\'')
        .and_then(|w| w.strip_suffix('\''))
        .map_or_else(|| word.to_owned(), |w| w.replace("'\\''", "'"))
}

/// The state of the launch shell setting, for `pctl herdr check` and the startup check.
pub fn check(client: &Client) -> Result<Value> {
    let config = herdr_config(client)?;
    let shell = default_shell(&config)?;
    let problem = shell_problem(shell.as_deref());
    let mut out = json!({"ok":problem.is_none(),"config":config,"default_shell":shell});
    if let Some(problem) = problem {
        out["problem"] = json!(refusal(&config, &problem));
    }
    Ok(out)
}

fn refusal(config: &Path, problem: &str) -> String {
    format!(
        "Herdr's [terminal] default_shell in {} is {problem}; PCTL starts harnesses on Herdr only through its launch shell: run `pctl herdr shell install`, set the default_shell line it prints there, then `herdr server reload-config`",
        config.display()
    )
}

/// Refuses a start on Herdr unless its default shell is this PCTL's launch shell.
pub fn ensure_ready(client: &Client) -> Result<()> {
    let config = herdr_config(client)?;
    if let Some(problem) = shell_problem(default_shell(&config)?.as_deref()) {
        bail!("{}", refusal(&config, &problem));
    }
    Ok(())
}

/// `pctl herdr shell install`: writes the launch shell for this pctl and the person's `shell`.
pub fn install(path: Option<&Path>, shell: Option<&Path>) -> Result<Value> {
    let path = match path {
        Some(p) => p.to_path_buf(),
        None => std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share"))
            })
            .context("HOME is unset; pass --path")?
            .join("pctl")
            .join("herdr-shell"),
    };
    ensure!(path.is_absolute(), "--path must be absolute");
    let pctl = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .context("this pctl's path")?;
    let shell = match shell {
        Some(s) => s.to_path_buf(),
        None => std::env::var_os("SHELL")
            .map(PathBuf::from)
            .filter(|s| {
                s.is_absolute()
                    && !std::fs::read_to_string(s).is_ok_and(|t| t.contains("pctl-herdr-shell"))
            })
            .unwrap_or_else(|| PathBuf::from("/bin/sh")),
    };
    ensure!(
        shell.is_absolute() && shell.is_file(),
        "--shell must be an absolute path to the person's shell"
    );
    let text = |p: &Path| p.to_str().map(sh_quote).context("path is not UTF-8");
    let runner = path.with_file_name(format!(
        "{}.runner",
        path.file_name()
            .context("launch shell filename")?
            .to_string_lossy()
    ));
    ensure!(
        shell != path && shell != runner,
        "the person shell cannot be the launch shell"
    );
    let runner_tmp = path.with_extension(format!("runner-{}", std::process::id()));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(&pctl, &runner_tmp)?;
    std::fs::set_permissions(&runner_tmp, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&runner_tmp, &runner)?;
    let script = SCRIPT
        .replace("@RUNNER@", &text(&runner)?)
        .replace("@PCTL@", &text(&pctl)?)
        .replace("@SHELL@", &text(&shell)?);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&temporary, script)?;
    std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&temporary, &path)?;
    let line = format!(
        "default_shell = {}",
        serde_json::to_string(&path.to_string_lossy())?
    );
    Ok(
        json!({"path":path,"pctl":pctl,"runner":runner,"shell":shell,
        "config_line":format!("[terminal] {line}"),"line":line}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_words_survive_the_shell() {
        let argv = ["claude", "--model", "it's", "a b", "$HOME", "`x`"];
        let words = argv
            .iter()
            .map(|a| sh_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        let out = mdv::process::command("/bin/sh")
            .args(["-c", "eval \"set -- $1\"; printf '%s\\n' \"$@\"", "sh"])
            .arg(&words)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            argv.join("\n") + "\n"
        );
    }

    #[test]
    fn the_shell_carries_its_marker() {
        assert_eq!(SCRIPT.lines().nth(1), Some(MARKER));
        assert!(SCRIPT.contains("pctl=@PCTL@") && SCRIPT.contains("@SHELL@"));
    }
}
