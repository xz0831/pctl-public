use crate::{
    id,
    theme::{Palette, ThemeName},
};
use anyhow::{Context, Result, bail, ensure};
use ratatui::style::Color;
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

pub(crate) struct ProjectActivity {
    pub(crate) project: String,
    pub(crate) last_attached: u64,
    pub(crate) activity: u64,
}
impl ProjectActivity {
    fn parse(output: &str) -> Vec<Self> {
        output
            .lines()
            .filter_map(|row| {
                let f: Vec<_> = row.split('\t').collect();
                (f.len() == 4).then(|| {
                    let n = |s: &str| s.parse::<u64>().unwrap_or(0);
                    Self {
                        project: f[3].into(),
                        last_attached: n(f[0]),
                        activity: n(f[1]),
                    }
                })
            })
            .collect()
    }
}

pub(crate) const NOT_CONTROL: &str = "#{==:#{client_control_mode},0}";

pub(crate) struct ClientActivity {
    pub(crate) pane: String,
    pub(crate) seconds: Option<u64>,
}
impl ClientActivity {
    pub(crate) fn parse(output: &str) -> Vec<Self> {
        output
            .lines()
            .filter_map(|row| {
                // Control clients issue observer commands, not person input.
                let fields: Vec<_> = row.split('\t').collect();
                if fields.len() != 3 || fields[2] != "0" {
                    return None;
                }
                Some(Self {
                    pane: fields[0].into(),
                    seconds: fields[1].parse().ok(),
                })
            })
            .collect()
    }
}

pub(crate) struct SessionAttachment {
    pub(crate) session: String,
    pub(crate) last_attached: String,
}
impl SessionAttachment {
    fn parse(output: &str) -> Vec<Self> {
        output
            .lines()
            .filter_map(|row| {
                let (session, last_attached) = row.split_once('\t')?;
                Some(Self {
                    session: session.into(),
                    last_attached: last_attached.into(),
                })
            })
            .collect()
    }
}

/// An endpoint only; construction never starts a server or creates state.
#[derive(Clone)]
pub(crate) struct Backend {
    pub(crate) state: PathBuf,
    tmux: PathBuf,
    /// Never over a control connection: the connection's own endpoint.
    direct: bool,
}

/// Runs one tmux command line over a long-lived control connection of a server. None: no ready
/// client, nothing sent. Registered by the app and the bridge; holds no strong reference to them.
pub(crate) type Connection = Arc<dyn Fn(&str) -> Option<Result<String>> + Send + Sync>;
static CONNECTIONS: Mutex<Vec<(PathBuf, Connection)>> = Mutex::new(Vec::new());

/// From now on, the read-only commands of this process to the server at `socket` go over
/// `connection` while it has a ready client, instead of a tmux process each.
pub(crate) fn connect(socket: PathBuf, connection: Connection) {
    let mut all = CONNECTIONS.lock().unwrap_or_else(|e| e.into_inner());
    all.retain(|(s, _)| *s != socket);
    all.push((socket, connection));
}

/// The command line for a control connection, when every command in `args` (`;` between them) is
/// one that reads and names what it reads (`-g`, `-a` or `-t`), so it does the same from a control
/// client as from a process that is attached to nothing. Anything else, and any argument with a
/// line break or NUL (the connection reads a line per command), takes the process path.
fn over_connection(args: &[&str]) -> Option<String> {
    for command in args.split(|a| *a == ";") {
        let (name, rest) = command.split_first()?;
        let has = |flag: char| {
            rest.iter()
                .any(|a| a.starts_with('-') && !a.starts_with("--") && a[1..].contains(flag))
        };
        let reads = match *name {
            "show-options" | "show-environment" => has('g') || has('t'),
            "list-panes" | "list-windows" => has('a') || has('t'),
            "capture-pane" | "has-session" => has('t'),
            "display-message" => has('p') && has('t'),
            "list-clients" | "list-sessions" => true,
            _ => false,
        };
        if !reads {
            return None;
        }
    }
    command_line(args)
}

/// Explicit control commands use one protocol line; the automatic read path keeps its allowlist.
pub(crate) fn command_line(args: &[&str]) -> Option<String> {
    let mut line = String::new();
    for command in args.split(|a| *a == ";") {
        let (name, rest) = command.split_first()?;
        if name.is_empty()
            || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            || command.iter().any(|a| a.contains(['\n', '\r', '\0']))
        {
            return None;
        }
        if !line.is_empty() {
            line.push_str(" ; ");
        }
        line.push_str(name);
        for a in rest {
            line.push_str(" '");
            line.push_str(&a.replace('\'', "'\\''"));
            line.push('\'');
        }
    }
    Some(line)
}

impl Backend {
    pub(crate) fn new(state: PathBuf, tmux: PathBuf) -> Self {
        Self {
            state,
            tmux,
            direct: false,
        }
    }
    /// This endpoint always starts tmux processes (a control connection's own endpoint).
    pub(crate) fn direct(mut self) -> Self {
        self.direct = true;
        self
    }
    pub(crate) fn tmux_cmd(&self) -> Command {
        let mut c = crate::child_command(&self.tmux);
        // Force the tmux client's UTF-8 transport independently of a harness's
        // minimal LANG/LC_* environment. Non-UTF8 clients sanitize our protocol
        // tab separators to underscores; never relax the strict row parser.
        c.arg("-u")
            .arg("-S")
            .arg(self.state.join("tmux.sock"))
            .arg("-f")
            .arg("/dev/null");
        crate::server_start::clear_caller_env(&mut c);
        c
    }
    /// File-backed subprocess I/O avoids pipe deadlocks even if an unexpected
    /// descendant retains a stdout descriptor. No agent terminal output is read.
    pub(crate) fn command_output(
        &self,
        command: &mut Command,
        input: Option<&[u8]>,
    ) -> Result<Output> {
        let prefix = format!("command-{}", id());
        let paths: Vec<_> = ["out", "err", "in"]
            .iter()
            .map(|s| self.state.join(format!("{prefix}.{s}")))
            .collect();
        let result = (|| -> Result<Output> {
            let stdout = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&paths[0])?;
            let stderr = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&paths[1])?;
            command
                .stdout(Stdio::from(stdout))
                .stderr(Stdio::from(stderr));
            if let Some(input) = input {
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&paths[2])?;
                file.write_all(input)?;
                drop(file);
                command.stdin(Stdio::from(File::open(&paths[2])?));
            } else {
                command.stdin(Stdio::null());
            }
            let mut child = command
                .spawn()
                .with_context(|| format!("cannot execute {}", self.tmux.display()))?;
            // Blocking wait on a helper thread: macOS timer coalescing stretches a 10 ms
            // poll sleep to ~70 ms, which made every tmux call ~80 ms.
            let pid = child.id();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(child.wait());
            });
            let status = match rx.recv_timeout(Duration::from_secs(3)) {
                Ok(status) => status?,
                Err(_) => {
                    let _ = crate::child_command("/bin/kill")
                        .args(["-9", &pid.to_string()])
                        .status();
                    bail!(
                        "tmux command timeout; outcome_unknown for mutations; inspect before retrying"
                    );
                }
            };
            Ok(Output {
                status,
                stdout: fs::read(&paths[0])?,
                stderr: fs::read(&paths[1])?,
            })
        })();
        for path in paths {
            let _ = fs::remove_file(path);
        }
        result
    }
    pub(crate) fn tm(&self, args: &[&str]) -> Result<String> {
        if let Some(out) = self.over_a_connection(args) {
            return out;
        }
        let o = self.command_output(self.tmux_cmd().args(args), None)?;
        ensure!(
            o.status.success(),
            "tmux {}: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&o.stderr).trim()
        );
        Ok(String::from_utf8(o.stdout)?
            .trim_end_matches('\n')
            .to_string())
    }
    /// `args` over this server's control connection: Some(answer) when it went that way. A tmux
    /// error is the command's own; a connection that did not answer leaves it to a process (it only
    /// reads, so running it again is safe).
    fn over_a_connection(&self, args: &[&str]) -> Option<Result<String>> {
        if self.direct {
            return None;
        }
        let line = over_connection(args)?;
        let socket = self.state.join("tmux.sock");
        let connection = CONNECTIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(s, _)| *s == socket)
            .map(|(_, c)| c.clone())?;
        match connection(&line)? {
            Ok(body) => Some(Ok(body.trim_end_matches('\n').to_string())),
            Err(e) => {
                let e = format!("{e:#}");
                let why = e.strip_prefix("tmux: ")?;
                Some(Err(anyhow::anyhow!(
                    "tmux {}: {why}",
                    args.first().unwrap_or(&"")
                )))
            }
        }
    }
    pub(crate) fn tm_input(&self, args: &[&str], input: &[u8]) -> Result<String> {
        let o = self.command_output(self.tmux_cmd().args(args), Some(input))?;
        ensure!(
            o.status.success(),
            "tmux write failed; outcome_unknown: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        Ok(String::from_utf8(o.stdout)?)
    }
    pub(crate) fn server_marker(&self) -> Result<String> {
        self.tm(&["show-options", "-gqv", "@pctl_instance"])
    }
    /// Input clients must not attach to a person's session: even ignore-size changes tmux's
    /// latest client and last-attached time. This unregistered session owns no agent windows.
    pub(crate) fn input_session(&self) -> Result<String> {
        let instance = self.server_marker()?;
        let instance = instance.trim();
        ensure!(
            !instance.is_empty()
                && instance
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-'),
            "not_sent: input server identity unavailable"
        );
        let session = format!("pctl-input-{instance}");
        let exists = format!("#{{S:#{{?#{{==:#{{session_name}},{session}}},1,}}}}");
        let message =
            "printf '%s\\n' 'PCTL guard. ^b ) back; ^b q exit'; exec /bin/sleep 2147483647";
        let command = format!("/bin/sh -c {}", crate::shell_quote(message));
        let create = format!(
            "new-session -d -s {session} -n 'PCTL internal input guard' -x 120 -y 3 -c / {} ; set-option -t {session} @pctl_input_helper {instance} ; set-option -t {session} @pctl_name 'PCTL internal input guard' ; set-option -t {session} status off",
            crate::shell_quote(&command)
        );
        // -F inserts the immediate commands in the same server queue. Concurrent creators see
        // the first session; no shell, retry loop, or linked project window is involved.
        self.tm(&["if-shell", "-F", &exists, "display-message -p", &create])?;
        let tags = self.tm(&[
            "display-message",
            "-p",
            "-t",
            &session,
            "#{@pctl_input_helper}:#{@pctl_input_navigation}:#{@pctl_name}",
        ])?;
        let mut tags = tags.splitn(3, ':');
        let owner = tags.next().unwrap_or_default();
        let navigation = tags.next().unwrap_or_default();
        let caption = tags.next().unwrap_or_default();
        ensure!(owner == instance, "not_sent: input helper identity changed");
        if navigation != "2" {
            self.configure_input_navigation()?;
            // Upgrade only our inert, unattached helper. A person who deliberately attached or
            // repurposed its pane must not have that pane replaced by an explanatory message.
            let inert = "#{&&:#{==:#{session_attached},0},#{&&:#{==:#{pane_in_mode},0},#{==:#{pane_current_command},sleep}}}";
            let explain = command_line(&[
                "resize-window",
                "-t",
                &session,
                "-x",
                "120",
                "-y",
                "3",
                ";",
                "respawn-pane",
                "-k",
                "-t",
                &session,
                &command,
            ])
            .expect("fixed helper command");
            if caption != "PCTL internal input guard" || navigation == "1" {
                self.tm(&["if-shell", "-F", "-t", &session, inert, &explain])?;
            }
            self.tm(&[
                "set-option",
                "-t",
                &session,
                "@pctl_name",
                "PCTL internal input guard",
                ";",
                "rename-window",
                "-t",
                &session,
                "PCTL internal input guard",
                ";",
                "set-option",
                "-t",
                &session,
                "@pctl_input_navigation",
                "2",
            ])?;
        }
        Ok(session)
    }
    pub(crate) fn version(&self) -> Result<String> {
        self.command_output(crate::child_command(&self.tmux).arg("-V"), None)
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    }
    pub(crate) fn launcher_path(&self, session: Option<&str>) -> Option<String> {
        let value = if let Some(session) = session {
            let global = self.tm(&["show-environment", "-g", "PATH"]).ok();
            self.tm(&["show-environment", "-t", session, "PATH"])
                .ok()
                .or(global)?
        } else if self.server_marker().is_ok() {
            self.tm(&["show-environment", "-g", "PATH"]).ok()?
        } else {
            return std::env::var("PATH").ok();
        };
        value.strip_prefix("PATH=").map(str::to_string)
    }
    pub(crate) fn project_activity(&self) -> Result<Vec<ProjectActivity>> {
        let rows = self.tm(&[
            "list-sessions",
            "-F",
            "#{session_last_attached}\t#{session_activity}\t#{session_id}\t#{@pctl_project}",
        ])?;
        Ok(ProjectActivity::parse(&rows))
    }
    pub(crate) fn active_selection(&self, session: &str) -> Result<(String, String)> {
        let active = self.tm(&[
            "display-message",
            "-p",
            "-t",
            session,
            "#{window_id}\t#{pane_id}",
        ])?;
        let (window, pane) = active.split_once('\t').unwrap_or_default();
        Ok((window.into(), pane.into()))
    }
    pub(crate) fn attach_person(&self, pane: &crate::Pane, outer: Option<&str>) -> Result<()> {
        let mut cmd = self.tmux_cmd();
        if let Some(outer) = outer {
            // Without -c tmux takes "the best client" of the session, which can be a control
            // client of ours; the person's is the non-control client that was active last.
            let person = self
                .tm(&[
                    "list-clients",
                    "-f",
                    crate::bridge::NOT_CONTROL,
                    "-F",
                    "#{client_activity} #{client_name}",
                ])
                .ok()
                .and_then(|rows| {
                    rows.lines()
                        .filter_map(|l| l.split_once(' '))
                        .max_by_key(|(t, _)| t.parse::<u64>().unwrap_or(0))
                        .map(|(_, name)| name.to_string())
                });
            cmd.env("TMUX", outer).arg("switch-client");
            if let Some(name) = &person {
                cmd.args(["-c", name]);
            }
            cmd.args(["-t", &pane.pane]);
        } else {
            self.tm(&["select-window", "-t", &pane.window])?;
            self.tm(&["select-pane", "-t", &pane.pane])?;
            cmd.args(["attach-session", "-t", &pane.session]);
        }
        ensure!(cmd.status()?.success(), "tmux attach/switch failed");
        Ok(())
    }
    pub(crate) fn retire_legacy_routes(&self) -> Result<()> {
        self.tm(&["set-option", "-s", "exit-empty", "off"])?;
        if let Ok(key) = self.tm(&["list-keys", "-T", "prefix", "m"])
            && key.split_whitespace().eq([
                "bind-key",
                "-T",
                "prefix",
                "m",
                "select-window",
                "-t",
                ":manager",
            ])
        {
            self.tm(&["unbind-key", "-T", "prefix", "m"])?;
        }
        let status = self.tm(&["show-options", "-gqv", "status-right"])?;
        let cleaned = without_marks_job(&status, &self.state, &self.tmux);
        if cleaned != status {
            self.tm(&["set-option", "-g", "status-right", &literal(&cleaned)])?;
        }
        Ok(())
    }
    pub(crate) fn legacy_sidebar_matches(&self, pane: &str, id: &str, instance: &str) -> bool {
        self.tm(&[
            "display-message",
            "-p",
            "-t",
            pane,
            "#{@pctl_sidebar}\t#{@pctl_sidebar_instance}\t#{@pctl_agent}END",
        ])
        .is_ok_and(|tags| tags == format!("{id}\t{}\tEND", instance))
    }
    /// The panes' default colours. The server has no terminal of its own, so a program that asks
    /// for the background (OSC 10/11) gets no answer unless tmux knows these.
    pub(crate) fn apply_terminal_colors(&self, p: &Palette) -> Result<()> {
        let hex = |c: Color| match c {
            Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
            _ => "default".to_string(),
        };
        let style = format!("fg={},bg={}", hex(p.term_fg), hex(p.term_bg));
        self.tm(&["set-option", "-g", "window-style", &style])?;
        self.tm(&["set-option", "-g", "window-active-style", &style])?;
        Ok(())
    }
    pub(crate) fn apply_theme_chrome(&self, theme: ThemeName) -> Result<()> {
        let p = theme.palette();
        self.apply_terminal_colors(&p)?;
        let hex = |c: Color| match c {
            Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
            _ => "default".to_string(),
        };
        let named = |v: [&str; 5]| v.map(String::from);
        let [bg, text, muted, accent, ink] = match theme {
            ThemeName::Classic => named(["default", "white", "colour7", "cyan", "black"]),
            ThemeName::Mono => named(["default"; 5]),
            _ => [p.bg, p.text, p.muted, p.accent, p.ink].map(hex),
        };
        let name = "#{?#{@pctl_tab},#{@pctl_tab},#{window_name}}";
        let selected = if theme == ThemeName::Mono {
            "reverse,bold".to_string()
        } else if theme == ThemeName::Classic {
            format!("fg={ink},bg={accent}")
        } else {
            format!("fg={ink},bg={accent},bold")
        };
        for (key, value) in [
            ("status-style", format!("bg={bg},fg={text}")),
            (
                "status-left",
                format!("#[{selected}] ◎ #{{?#{{@pctl_name}},#{{@pctl_name}},PCTL}} #[default] "),
            ),
            ("status-left-length", "40".into()),
            (
                "status-right",
                format!("#[fg={muted}] ^b s tree  q detach "),
            ),
            ("status-right-length", "80".into()),
            ("status-interval", "5".into()),
            ("window-status-format", format!("#[fg={muted}] #I:{name} ")),
            (
                "window-status-current-format",
                format!("#[fg={accent},bold] ▸ #I:{name} "),
            ),
            ("pane-border-style", format!("fg={muted}")),
            ("pane-active-border-style", format!("fg={accent}")),
            ("message-style", format!("fg={text},bg={bg}")),
        ] {
            self.tm(&["set-option", "-g", key, &value])?;
        }
        self.configure_input_navigation()?;
        self.tm(&["bind-key", "q", "detach-client"])?;
        Ok(())
    }
    fn configure_input_navigation(&self) -> Result<()> {
        // Preserve the tree's project/tab order. Raw tmux administration can still see the helper.
        let name = "#{?#{@pctl_tab},#{@pctl_tab},#{window_name}}";
        let tree = format!(
            "#{{?window_format,{name},#{{?session_format,#{{?#{{@pctl_name}},#{{@pctl_name}},#{{session_name}}}},#{{pane_current_command}}}}}}"
        );
        self.tm(&[
            "bind-key",
            "s",
            "choose-tree",
            "-Zw",
            "-f",
            "#{!=:#{m:pctl-input-*,#{session_name}},1}",
            "-F",
            &tree,
        ])?;
        for (key, order, comparison) in [("(", "nr", "<"), (")", "n", ">")] {
            let visible = "#{!=:#{m:pctl-input-*,#{session_name}},1}";
            let all = format!("#{{S/{order}:#{{?{visible},#{{session_id}} ,}}}}");
            let after = format!(
                "#{{S/{order}:#{{?#{{&&:{visible},#{{{comparison}:#{{session_name}},#{{client_session}}}}}},#{{session_id}} ,}}}}"
            );
            let first = |ids: &str| format!("#{{s| .*||:{ids}}}");
            let target = format!("#{{?{after},{},{}}}", first(&after), first(&all));
            let changed = format!("#{{&&:#{{!=:{target},}},#{{!=:#{{session_id}},{target}}}}}");
            let switch = command_line(&["switch-client", "-t", &target]).expect("session target");
            let choose = command_line(&["if-shell", "-F", &changed, &switch])
                .expect("visible session condition");
            // Native format expansion, no shell. One switch preserves client_last_session;
            // when this is the only visible session it sends no switch or focus event.
            let commands =
                command_line(&["run-shell", "-C", &choose]).expect("visible session binding");
            self.tm(&["bind-key", key, &commands])?;
        }
        Ok(())
    }
    pub(crate) fn client_activity(&self) -> Result<Vec<ClientActivity>> {
        let output = self.tm(&[
            "list-clients",
            "-F",
            "#{pane_id}\t#{client_activity}\t#{client_control_mode}",
        ])?;
        Ok(ClientActivity::parse(&output))
    }
    pub(crate) fn raw_client_sessions(&self) -> Result<Vec<String>> {
        let output = self.tm(&["list-clients", "-f", NOT_CONTROL, "-F", "#{session_id}"])?;
        Ok(output.lines().map(str::to_string).collect())
    }
    pub(crate) fn session_attachments(&self) -> Result<Vec<SessionAttachment>> {
        let output = self.tm(&[
            "list-sessions",
            "-F",
            "#{session_id}\t#{session_last_attached}",
        ])?;
        Ok(SessionAttachment::parse(&output))
    }
}

fn without_marks_job(value: &str, state: &Path, tmux: &Path) -> String {
    let tail = format!(
        " {} {} {} {} {} {})",
        crate::shell_quote("--state"),
        crate::shell_quote(&state.to_string_lossy()),
        crate::shell_quote("--tmux"),
        crate::shell_quote(&tmux.to_string_lossy()),
        crate::shell_quote("session"),
        crate::shell_quote("marks")
    );
    let mut out = value.to_string();
    let mut scan = 0;
    while let Some(offset) = out[scan..].find(&tail) {
        let end = scan + offset;
        scan = end + tail.len();
        let start = out[..end].rmatch_indices("#(").find_map(|(start, _)| {
            let head = &out[start + 2..end];
            let exe = head
                .strip_prefix('\'')?
                .strip_suffix('\'')?
                .replace("'\\''", "'");
            (Path::new(&exe)
                .file_name()
                .is_some_and(|name| name == "pctl")
                && crate::shell_quote(&exe) == head)
                .then_some(start)
        });
        let Some(start) = start else {
            continue;
        };
        out.replace_range(start..end + tail.len(), "");
        scan = start;
    }
    if out != value {
        out = out.replace("^b s tree  m manager  q detach", "^b s tree  q detach");
    }
    out
}

/// tmux reads an argument that ends in ";" as a command separator; "\;" keeps it literal.
pub(crate) fn literal(v: &str) -> String {
    match v.strip_suffix(';') {
        Some(head) => format!("{head}\\;"),
        None => v.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn retires_only_generated_jobs_for_this_state_and_tmux() {
        let state = Path::new("/tmp/one 'state");
        let tmux = Path::new("/bin/tmux");
        let job = |state: &Path, extra: &str| {
            format!(
                "#({} {} {} {} {} {} {}{extra})",
                crate::shell_quote("/old's directory/pctl"),
                crate::shell_quote("--state"),
                crate::shell_quote(&state.to_string_lossy()),
                crate::shell_quote("--tmux"),
                crate::shell_quote(&tmux.to_string_lossy()),
                crate::shell_quote("session"),
                crate::shell_quote("marks")
            )
        };
        let value = format!(
            "user #(date) {} │ ^b s tree  m manager  q detach",
            job(state, "")
        );
        assert_eq!(
            without_marks_job(&value, state, tmux),
            "user #(date)  │ ^b s tree  q detach"
        );
        let nested_path = job(state, "").replace("/old", "/nested#(old");
        assert_eq!(without_marks_job(&nested_path, state, tmux), "");
        let custom = job(state, "")
            .replace("/old", "/custom")
            .replace("/pctl'", "/echo'");
        let mixed = format!("{custom} {}", job(state, ""));
        assert_eq!(without_marks_job(&mixed, state, tmux), format!("{custom} "));
        for other in [
            job(Path::new("/other"), ""),
            job(state, " --other"),
            "#(echo 'session' 'marks')".into(),
        ] {
            assert_eq!(without_marks_job(&other, state, tmux), other);
        }
    }
    #[test]
    fn a_trailing_semicolon_stays_literal() {
        assert_eq!(super::literal("a;"), "a\\;");
        assert_eq!(super::literal("a;b"), "a;b");
        assert_eq!(super::literal("x"), "x");
    }
    #[test]
    fn project_activity_preserves_native_rows_and_numeric_fallback() {
        let rows = ProjectActivity::parse(&format!(
            "bad\t0\t$0\tone\n{}\t{}\t$1\ttwo\n0\t0\t$2\tthree\textra\n",
            u64::MAX,
            u64::MAX - 1
        ));
        assert_eq!(
            rows.iter()
                .map(|r| (r.project.as_str(), r.last_attached, r.activity))
                .collect::<Vec<_>>(),
            vec![("one", 0, 0), ("two", u64::MAX, u64::MAX - 1)]
        );
    }

    #[test]
    fn observations_keep_raw_clients_and_attachment_text() {
        let output = format!(
            "%0\t0\t0\n%1\t42\t1\n%2\tbad\t0\n%3\t4\t0\textra\n%4\t{}\t0\nmalformed\n",
            u64::MAX
        );
        let clients = ClientActivity::parse(&output);
        assert_eq!(
            clients
                .iter()
                .map(|c| (c.pane.as_str(), c.seconds))
                .collect::<Vec<_>>(),
            vec![("%0", Some(0)), ("%2", None), ("%4", Some(u64::MAX))]
        );
        let sessions =
            SessionAttachment::parse("$0\t001\nmalformed\n$0\t2\n$1\t\n$2\tbad\textra\n");
        assert_eq!(
            sessions
                .iter()
                .map(|s| (s.session.as_str(), s.last_attached.as_str()))
                .collect::<Vec<_>>(),
            vec![("$0", "001"), ("$0", "2"), ("$1", ""), ("$2", "bad\textra")]
        );
    }

    #[test]
    fn only_reads_that_name_their_target_go_over_a_connection() {
        let line = |a: &[&str]| over_connection(a);
        assert_eq!(
            line(&["show-options", "-gqv", "@pctl_instance"]).as_deref(),
            Some("show-options '-gqv' '@pctl_instance'")
        );
        assert_eq!(
            line(&[
                "capture-pane",
                "-p",
                "-e",
                "-t",
                "%1",
                ";",
                "display-message",
                "-p",
                "-t",
                "%1",
                "#{pane_id}\t#{pane_title}"
            ])
            .as_deref(),
            Some(
                "capture-pane '-p' '-e' '-t' '%1' ; display-message '-p' '-t' '%1' '#{pane_id}\t#{pane_title}'"
            )
        );
        assert_eq!(
            line(&["show-environment", "-t", "it's", "PATH"]).as_deref(),
            Some("show-environment '-t' 'it'\\''s' 'PATH'"),
            "a quote in an argument stays one argument"
        );
        for ok in [
            &["list-panes", "-a", "-F", "#{pane_id}"][..],
            &["list-clients", "-F", "#{client_tty}"],
            &["show-environment", "-g", "PATH"],
            &["has-session", "-t", "=s"],
        ] {
            assert!(line(ok).is_some(), "{ok:?}");
        }
        for refused in [
            // The current session of a control client is not a process's: no target, no connection.
            &["show-environment", "PATH"][..],
            &["display-message", "-p", "#{session_name}"],
            &["list-panes", "-F", "#{pane_id}"],
            // Anything that changes something goes as a process, as before.
            &["send-keys", "-t", "%1", "-l", "x"],
            &["set-option", "-g", "@x", "1"],
            &["kill-server"],
            // A line break would end the command on a connection.
            &["show-options", "-gqv", "a\nb"],
            &["list-panes", "-a", ";", "send-keys", "-t", "%1", "x"],
            &[],
        ] {
            assert!(line(refused).is_none(), "{refused:?}");
        }
    }
    #[test]
    fn endpoint_construction_and_clone_do_not_initialize_state() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("absent");
        let endpoint = Backend::new(state.clone(), "tmux".into());
        let clone = endpoint.clone();
        assert_eq!(clone.state, state);
        assert!(
            !state.exists(),
            "app preflight must remain free of state writes"
        );
    }

    #[test]
    fn launcher_path_preserves_session_global_unset_and_caller_fallbacks() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("s");
        fs::create_dir(&state).unwrap();
        let script = dir.path().join("tmux");
        let data = crate::shell_quote(&dir.path().to_string_lossy());
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nd={data}\ncase \"$6 $7\" in\n\
                 'show-options -gqv') f=server ;;\n\
                 'show-environment -g') f=global ;;\n\
                 'show-environment -t') [ \"$8\" = '$1' ] || exit 2; f=session ;;\n\
                 *) exit 2 ;;\nesac\n\
                 value=$(cat \"$d/$f\") || exit 1\n\
                 [ \"$value\" != failure ] || exit 1\nprintf '%s\\n' \"$value\"\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        for (file, value) in [
            ("server", "instance"),
            ("global", "PATH=/global"),
            ("session", "PATH=/session"),
        ] {
            fs::write(dir.path().join(file), value).unwrap();
        }
        let endpoint = Backend::new(state, script);
        assert_eq!(
            endpoint.launcher_path(Some("$1")).as_deref(),
            Some("/session")
        );
        fs::write(dir.path().join("session"), "failure").unwrap();
        assert_eq!(
            endpoint.launcher_path(Some("$1")).as_deref(),
            Some("/global")
        );
        assert_eq!(endpoint.launcher_path(None).as_deref(), Some("/global"));
        fs::write(dir.path().join("session"), "-PATH").unwrap();
        assert_eq!(
            endpoint.launcher_path(Some("$1")),
            None,
            "an explicitly unset PATH never uses global"
        );
        fs::write(dir.path().join("global"), "failure").unwrap();
        fs::write(dir.path().join("session"), "PATH=/session").unwrap();
        assert_eq!(
            endpoint.launcher_path(Some("$1")).as_deref(),
            Some("/session")
        );
        fs::write(dir.path().join("server"), "failure").unwrap();
        assert_eq!(endpoint.launcher_path(None), std::env::var("PATH").ok());
    }
}
