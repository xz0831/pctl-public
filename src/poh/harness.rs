//! Native argv, stream decoding, and writable state exceptions share one harness table.
use super::ledger::{Run, Task, Terminal, Usage};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy)]
enum Codec {
    Claude,
    Local,
    Codex,
    Opencode,
}
#[derive(Clone, Copy)]
pub struct StatePath {
    pub variable: &'static str,
    pub fallback: &'static str,
    pub suffix: &'static str,
    pub literal: bool,
    pub create: bool,
}
#[derive(Clone, Copy, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Boundary {
    Outer,
    Native,
}
impl Boundary {
    pub fn name(self) -> &'static str {
        match self {
            Self::Outer => "outer",
            Self::Native => "native",
        }
    }
}
pub struct Harness {
    pub boundary: Boundary,
    pub loads: &'static str,
    pub name: &'static str,
    first: &'static [&'static str],
    follow: &'static [&'static str],
    codec: Codec,
    pub state: &'static [StatePath],
    pub read_state: &'static [&'static [StatePath]],
    pub compaction: Option<(&'static str, &'static str)>,
    pub temp_environment: &'static [&'static str],
}
pub enum Screen {
    Managed {
        kind: &'static str,
        args: Vec<String>,
    },
    Shell {
        kind: &'static str,
        argv: Vec<String>,
    },
}
const CLAUDE: &[&str] = &[
    "--setting-sources",
    "project,local",
    "--strict-mcp-config",
    "--mcp-config",
    "{\"mcpServers\":{}}",
    "-p",
    "{prompt}",
    "--output-format",
    "stream-json",
    "--verbose",
    "--dangerously-skip-permissions",
    "--effort",
    "{effort}",
];
const CLAUDE_FOLLOW: &[&str] = &["--resume", "{conversation}"];
const CODEX: &[&str] = &[
    "exec",
    "--ignore-user-config",
    "--json",
    "--skip-git-repo-check",
    "-m",
    "{model}",
    "-c",
    "model_reasoning_effort={effort_json}",
    "-c",
    "approval_policy=\"never\"",
];
const CODEX_FOLLOW: &[&str] = &[
    "exec",
    "resume",
    "--ignore-user-config",
    "--json",
    "--skip-git-repo-check",
    "-m",
    "{model}",
    "-c",
    "model_reasoning_effort={effort_json}",
    "-c",
    "approval_policy=\"never\"",
];
const OPENCODE: &[&str] = &[
    "--standalone",
    "run",
    "--format",
    "json",
    "--auto",
    "--model",
    "{model}",
];
const CLAUDE_STATE: &[StatePath] = &[StatePath {
    variable: "CLAUDE_CONFIG_DIR",
    fallback: ".claude",
    suffix: "projects",
    literal: false,
    create: false,
}];
const LOCAL_STATE: &[StatePath] = &[
    StatePath {
        variable: "AGENT_ON_STATE",
        fallback: ".local/state/agent-on",
        suffix: "",
        literal: false,
        create: false,
    },
    StatePath {
        variable: "AGENT_ON_HOME",
        fallback: ".local/share/agent-on",
        suffix: ".knowledge.lock",
        literal: true,
        create: false,
    },
    StatePath {
        variable: "AGENT_ON_HOME",
        fallback: ".local/share/agent-on",
        suffix: "knowledge",
        literal: false,
        create: false,
    },
];
const CODEX_STATE: &[StatePath] = &[StatePath {
    variable: "CODEX_HOME",
    fallback: ".codex",
    suffix: "",
    literal: false,
    create: false,
}];
const OPENCODE_STATE: &[StatePath] = &[
    StatePath {
        variable: "XDG_CACHE_HOME",
        fallback: ".cache",
        suffix: "opencode",
        literal: false,
        create: true,
    },
    StatePath {
        variable: "XDG_STATE_HOME",
        fallback: ".local/state",
        suffix: "opencode",
        literal: false,
        create: true,
    },
    StatePath {
        variable: "XDG_CONFIG_HOME",
        fallback: ".config",
        suffix: "opencode",
        literal: false,
        create: true,
    },
    StatePath {
        variable: "XDG_DATA_HOME",
        fallback: ".local/share",
        suffix: "opencode/log",
        literal: false,
        create: false,
    },
    StatePath {
        variable: "XDG_DATA_HOME",
        fallback: ".local/share",
        suffix: "opencode/shell",
        literal: false,
        create: false,
    },
    StatePath {
        variable: "XDG_DATA_HOME",
        fallback: ".local/share",
        suffix: "opencode/opencode.db",
        literal: true,
        create: false,
    },
    StatePath {
        variable: "XDG_DATA_HOME",
        fallback: ".local/share",
        suffix: "opencode/opencode.db-wal",
        literal: true,
        create: false,
    },
    StatePath {
        variable: "XDG_DATA_HOME",
        fallback: ".local/share",
        suffix: "opencode/opencode.db-shm",
        literal: true,
        create: false,
    },
];
const KEYCHAIN_READ: &[StatePath] = &[StatePath {
    variable: "HOME",
    fallback: "",
    suffix: "Library/Keychains",
    literal: false,
    create: false,
}];
const CLAUDE_READ: &[StatePath] = &[
    StatePath {
        variable: "CLAUDE_CONFIG_DIR",
        fallback: ".claude",
        suffix: "",
        literal: false,
        create: false,
    },
    StatePath {
        variable: "HOME",
        fallback: "",
        suffix: ".claude.json",
        literal: true,
        create: false,
    },
];
const LOCAL_READ: &[StatePath] = &[
    StatePath {
        variable: "AGENT_ON_STATE",
        fallback: ".local/state/agent-on",
        suffix: "",
        literal: false,
        create: false,
    },
    StatePath {
        variable: "AGENT_ON_HOME",
        fallback: ".local/share/agent-on",
        suffix: "",
        literal: false,
        create: false,
    },
    StatePath {
        variable: "XDG_CONFIG_HOME",
        fallback: ".config",
        suffix: "agent-on",
        literal: false,
        create: false,
    },
];
const OPENCODE_READ: &[StatePath] = &[
    StatePath {
        variable: "XDG_CONFIG_HOME",
        fallback: ".config",
        suffix: "opencode",
        literal: false,
        create: false,
    },
    StatePath {
        variable: "XDG_STATE_HOME",
        fallback: ".local/state",
        suffix: "opencode",
        literal: false,
        create: false,
    },
    StatePath {
        variable: "XDG_DATA_HOME",
        fallback: ".local/share",
        suffix: "opencode",
        literal: false,
        create: false,
    },
    StatePath {
        variable: "XDG_CACHE_HOME",
        fallback: ".cache",
        suffix: "opencode",
        literal: false,
        create: false,
    },
];
pub const HARNESSES: [Harness; 4] = [
    Harness {
        boundary: Boundary::Outer,
        loads: "Project instructions and skills; project/local settings; strict empty MCP; no user settings hooks",
        name: "claude",
        first: CLAUDE,
        follow: CLAUDE_FOLLOW,
        codec: Codec::Claude,
        compaction: Some(("system", "compact_boundary")),
        temp_environment: &["CLAUDE_CODE_TMPDIR", "CLAUDE_TMPDIR"],
        state: CLAUDE_STATE,
        read_state: &[CLAUDE_READ, KEYCHAIN_READ],
    },
    Harness {
        boundary: Boundary::Outer,
        loads: "Project instructions and skills; project/local settings; strict empty MCP; no user settings hooks; route accounting separate",
        name: "claude-on",
        first: CLAUDE,
        follow: CLAUDE_FOLLOW,
        codec: Codec::Local,
        compaction: Some(("system", "compact_boundary")),
        temp_environment: &["CLAUDE_CODE_TMPDIR", "CLAUDE_TMPDIR"],
        state: LOCAL_STATE,
        read_state: &[CLAUDE_READ, LOCAL_READ],
    },
    Harness {
        boundary: Boundary::Native,
        loads: "Project instructions and skills; user configuration disabled; native filesystem/network profile",
        name: "codex",
        first: CODEX,
        follow: CODEX_FOLLOW,
        codec: Codec::Codex,
        compaction: None,
        temp_environment: &[],
        state: CODEX_STATE,
        read_state: &[CODEX_STATE],
    },
    Harness {
        boundary: Boundary::Outer,
        loads: "Project instructions and skills; native configuration; web tools denied without --net; global plugin inventory unproved",
        name: "opencode",
        first: OPENCODE,
        follow: &["--session", "{conversation}"],
        codec: Codec::Opencode,
        compaction: None,
        temp_environment: &[],
        state: OPENCODE_STATE,
        read_state: &[OPENCODE_READ],
    },
];
pub fn get(name: &str) -> Result<&'static Harness> {
    HARNESSES
        .iter()
        .find(|h| h.name == name)
        .context("worker harness must be claude, claude-on, codex or opencode")
}
impl Harness {
    pub fn screen(&self, model: &str, effort: &str, conversation: &str) -> Screen {
        let argv = self.screen_argv(model, effort, conversation);
        match self.codec {
            Codec::Local => Screen::Shell {
                kind: "claude",
                argv,
            },
            _ => Screen::Managed {
                kind: self.name,
                args: argv[1..].to_vec(),
            },
        }
    }
    pub fn argv(
        &self,
        run: &Run,
        task: &Task,
        folder: &Path,
        prompt: &str,
        conversation: Option<&str>,
    ) -> Result<Vec<String>> {
        let (access, net) = (task.access, task.net);
        let values = BTreeMap::from([
            ("prompt", prompt.to_owned()),
            ("model", run.model.clone()),
            ("effort", run.effort.clone()),
            ("effort_json", json!(run.effort).to_string()),
            ("conversation", conversation.unwrap_or_default().into()),
        ]);
        let expand = |input: &&str| {
            values.iter().fold(input.to_string(), |s, (key, value)| {
                s.replace(&format!("{{{key}}}"), value)
            })
        };
        let mut argv = vec![self.name.into()];
        match self.codec {
            Codec::Local => argv.extend(["--json".into(), run.model.clone()]),
            Codec::Claude | Codec::Codex | Codec::Opencode => {}
        }
        let first = match (self.codec, conversation.is_some()) {
            (Codec::Codex, true) => self.follow,
            _ => self.first,
        };
        argv.extend(first.iter().map(expand));
        if conversation.is_some() && !matches!(self.codec, Codec::Codex) {
            argv.extend(self.follow.iter().map(expand));
        }
        match self.codec {
            Codec::Claude | Codec::Local => {
                // Route launchers scrub CLAUDE_* variables. Their settings overlay preserves
                // these shell-temp values after the launcher has established its own credentials.
                let environment: BTreeMap<_, _> = self
                    .temp_environment
                    .iter()
                    .map(|key| (*key, folder.join("tmp")))
                    .collect();
                argv.extend(["--settings".into(), json!({"env":environment}).to_string()]);
                if matches!(self.codec, Codec::Claude) {
                    argv.extend(["--model".into(), run.model.clone()]);
                }
                if !net {
                    argv.extend(["--disallowedTools".into(), "WebFetch,WebSearch".into()]);
                }
            }
            Codec::Codex => {
                // Keep native shell network policy even for an open task that did not grant networking.
                argv.extend([
                    "-c".into(),
                    format!(
                        "shell_environment_policy.set.PCTL_RUN={}",
                        json!(format!("{}/{}", run.task, run.attempt))
                    ),
                ]);
                for key in ["TMPDIR", "TEMP", "TMP"] {
                    argv.extend([
                        "-c".into(),
                        format!(
                            "shell_environment_policy.set.{key}={}",
                            json!(folder.join("tmp"))
                        ),
                    ]);
                }
                if super::access::native_unrestricted(access, net) && task.deny_read.is_empty() {
                    argv.extend(["-c".into(), "sandbox_mode=\"danger-full-access\"".into()]);
                } else {
                    let mut filesystem = BTreeMap::from([(PathBuf::from("/"), "read")]);
                    let protected = super::access::protected_paths()?;
                    let own = self.read_paths()?;
                    let unreadable = |path: &Path| {
                        access != super::ledger::Access::Open
                            && protected.iter().any(|root| path.starts_with(root))
                            && !own.iter().any(|(root, literal)| {
                                if *literal {
                                    path == root
                                } else {
                                    path.starts_with(root)
                                }
                            })
                    };
                    let git = super::access::rules(
                        access,
                        &run.cwd,
                        folder,
                        &task.writable,
                        super::access::ControlScope {
                            root: task.project_root.as_deref().unwrap_or(&run.cwd),
                            writable: &task.writable_control,
                        },
                    )?;
                    for (path, _) in
                        super::access::write_paths(access, &run.cwd, folder, &task.writable)?
                            .into_iter()
                            .chain(git.writable)
                    {
                        let permission = if unreadable(&path) { "deny" } else { "write" };
                        filesystem.insert(path, permission);
                    }
                    for (path, _) in git.read_only {
                        let permission = if unreadable(&path) { "deny" } else { "read" };
                        filesystem.insert(path, permission);
                    }
                    if access != super::ledger::Access::Open {
                        for path in protected {
                            filesystem.insert(path, "deny");
                        }
                        for (path, _) in own {
                            filesystem.insert(path, "read");
                        }
                    }
                    for path in &task.deny_read {
                        filesystem.insert(path.clone(), "deny");
                    }
                    let entries = filesystem
                        .iter()
                        .map(|(path, access)| format!("{}={}", json!(path), json!(access)))
                        .collect::<Vec<_>>()
                        .join(",");
                    argv.extend([
                        "-c".into(),
                        "default_permissions=\"pctl_run\"".into(),
                        "-c".into(),
                        format!("permissions.pctl_run.filesystem={{{entries}}}"),
                        "-c".into(),
                        format!("permissions.pctl_run.network.enabled={net}"),
                    ]);
                }
                argv.extend([
                    "-c".into(),
                    format!("web_search=\"{}\"", if net { "live" } else { "disabled" }),
                ]);
                if let Some(id) = conversation {
                    argv.push(id.into());
                }
                argv.push(prompt.into());
            }
            Codec::Opencode => argv.push(prompt.into()),
        }
        Ok(argv)
    }
    pub fn environment(&self, net: bool, folder: &Path) -> Vec<(&'static str, String)> {
        let mut environment = match self.codec {
            Codec::Opencode => vec![
                ("OPENCODE_DISABLE_CLAUDE_CODE", "1".into()),
                (
                    "OPENCODE_PERMISSION",
                    if net {
                        json!({"*":"allow"})
                    } else {
                        json!({"*":"allow","webfetch":"deny","websearch":"deny"})
                    }
                    .to_string(),
                ),
            ],
            _ => vec![],
        };
        for key in ["TMPDIR", "TEMP", "TMP"]
            .iter()
            .chain(self.temp_environment)
        {
            environment.push((*key, folder.join("tmp").to_string_lossy().into_owned()));
        }
        environment
    }
    pub fn prepare_state(&self) -> Result<()> {
        for (entry, (path, _)) in self.state.iter().zip(self.state_paths()?) {
            if entry.create {
                std::fs::create_dir_all(path)?;
            }
        }
        Ok(())
    }
    pub fn read_paths(&self) -> Result<Vec<(PathBuf, bool)>> {
        self.paths(self.read_state.iter().flat_map(|paths| paths.iter()))?
            .into_iter()
            .map(|(path, literal)| Ok((super::access::resolved(&path)?, literal)))
            .collect()
    }
    pub fn state_paths(&self) -> Result<Vec<(PathBuf, bool)>> {
        self.paths(self.state.iter())
    }
    fn paths<'a>(
        &self,
        entries: impl Iterator<Item = &'a StatePath>,
    ) -> Result<Vec<(PathBuf, bool)>> {
        let home = PathBuf::from(std::env::var_os("HOME").context("HOME is unset")?);
        entries
            .map(|p| {
                let root = std::env::var_os(p.variable)
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home.join(p.fallback));
                Ok((root.join(p.suffix), p.literal))
            })
            .collect()
    }
    pub fn consume(&self, value: &Value, stream: &mut Stream) {
        match self.codec {
            Codec::Claude | Codec::Local => {
                if let Some(parts) = value["message"]["content"].as_array() {
                    for part in parts {
                        if part["type"] == "tool_use" {
                            stream.tools.insert(
                                part["id"].as_str().unwrap_or("tool").into(),
                                part["name"].as_str().unwrap_or("tool").into(),
                            );
                        }
                        if part["type"] == "tool_result" {
                            stream
                                .tools
                                .remove(part["tool_use_id"].as_str().unwrap_or("tool"));
                        }
                    }
                }
            }
            Codec::Codex => {
                if matches!(
                    value["item"]["type"].as_str(),
                    Some("command_execution" | "mcp_tool_call" | "web_search")
                ) {
                    let id = value["item"]["id"].as_str().unwrap_or("command");
                    if value["type"] == "item.started" {
                        stream.tools.insert(
                            id.into(),
                            value["item"]["tool"].as_str().unwrap_or("command").into(),
                        );
                    }
                    if value["type"] == "item.completed" {
                        stream.tools.remove(id);
                    }
                }
            }
            Codec::Opencode => {
                if value["type"] == "tool_use" {
                    let id = value["part"]["callID"]
                        .as_str()
                        .or_else(|| value["part"]["id"].as_str())
                        .unwrap_or("tool");
                    match value["part"]["state"]["status"].as_str() {
                        Some("pending" | "running") => {
                            stream.tools.insert(
                                id.into(),
                                value["part"]["tool"].as_str().unwrap_or("tool").into(),
                            );
                        }
                        Some("completed" | "error") => {
                            stream.tools.remove(id);
                        }
                        _ => {}
                    }
                }
            }
        }

        stream.activity = if self.compaction.is_some_and(|(kind, subtype)| {
            value["type"] == kind && value["subtype"] == subtype && value["isReplay"] != true
        }) {
            Activity::Compaction
        } else {
            Activity::Other
        };
        match self.codec {
            Codec::Claude | Codec::Local => {
                set_string(&mut stream.conversation, &value["session_id"]);
                if value["type"] == "assistant" {
                    set_string(&mut stream.usage.model_used, &value["message"]["model"]);
                    if let Some(content) = value["message"]["content"].as_array() {
                        for part in content {
                            if part["type"] == "text" {
                                stream.text(&part["text"]);
                            }
                            if part["type"] == "tool_use" {
                                stream.activity = Activity::Tool;
                                stream.progress(&json!(format!(
                                    "{} {}",
                                    part["name"].as_str().unwrap_or("tool"),
                                    part["input"]
                                )));
                            }
                        }
                    }
                }
                if value["type"] == "user"
                    && value["message"]["content"]
                        .as_array()
                        .is_some_and(|parts| parts.iter().any(|part| part["type"] == "tool_result"))
                {
                    stream.activity = Activity::Tool;
                }
                if value["type"] == "tool_progress" {
                    stream.activity = Activity::Tool;
                    stream.progress(&value["tool_name"]);
                }
                if value["type"] == "result" {
                    stream.terminal = Some(if value["is_error"] == true {
                        Terminal::Failed
                    } else {
                        Terminal::Ok
                    });
                    stream.text(&value["result"]);
                    stream.usage.input = value["usage"]["input_tokens"].as_u64();
                    stream.usage.cached = value["usage"]["cache_read_input_tokens"].as_u64();
                    stream.usage.output = value["usage"]["output_tokens"].as_u64();
                    stream.usage.reasoning =
                        value["usage"]["output_tokens_details"]["thinking_tokens"].as_u64();
                    if matches!(self.codec, Codec::Claude) {
                        stream.usage.cost_reported = value["total_cost_usd"].as_f64();
                        stream.usage.cost_kind = stream
                            .usage
                            .cost_reported
                            .map(|_| "harness_estimate".into());
                    }
                }
                if matches!(self.codec, Codec::Local)
                    && value.get("type").is_none()
                    && value["command"] == "launch"
                {
                    set_string(&mut stream.usage.model_used, &value["wire_model"]);
                    if let Some(cost) = value["cost_line"]
                        .as_str()
                        .and_then(|s| s.split('$').nth(1))
                        .and_then(|s| s.split_whitespace().next())
                        .and_then(|s| s.parse::<f64>().ok())
                    {
                        stream.usage.cost_reported = Some(cost);
                        stream.usage.cost_kind = Some("route".into());
                    }
                }
                if value.get("type").is_none() && value.get("error").is_some() {
                    stream.text(&value["error"]);
                }
                if value["type"] == "rate_limit_event"
                    && value["rate_limit_info"]["status"] == "rejected"
                {
                    stream.terminal = Some(Terminal::Limited);
                    stream.retry = value["rate_limit_info"].get("resetsAt").cloned();
                }
            }
            Codec::Codex => {
                if value["type"] == "thread.started" {
                    set_string(&mut stream.conversation, &value["thread_id"]);
                }
                if value["type"] == "item.started" && value["item"]["type"] == "command_execution" {
                    stream.progress(&value["item"]["command"]);
                }
                if value["type"] == "item.completed" && value["item"]["type"] == "agent_message" {
                    stream.text(&value["item"]["text"]);
                }
                if value["type"] == "turn.completed" {
                    stream.terminal = Some(Terminal::Ok);
                    stream.usage.input = value["usage"]["input_tokens"].as_u64();
                    stream.usage.cached = value["usage"]["cached_input_tokens"].as_u64();
                    stream.usage.output = value["usage"]["output_tokens"].as_u64();
                    stream.usage.reasoning = value["usage"]["reasoning_output_tokens"].as_u64();
                }
                if value["type"] == "turn.failed" {
                    stream.terminal = Some(Terminal::Failed);
                    stream.text(&value["error"]["message"]);
                }
                if value["type"] == "error" {
                    stream.text(&value["message"]);
                }
            }
            Codec::Opencode => {
                set_string(&mut stream.conversation, &value["sessionID"]);
                if value["type"] == "text" {
                    stream.text(&value["part"]["text"]);
                }
                if value["type"] == "tool_use" {
                    stream.progress(&value["part"]["state"]["title"]);
                }
                if value["type"] == "step_finish" {
                    if value["part"]["reason"] == "stop" {
                        stream.terminal = Some(Terminal::Ok);
                    }
                    add_observed(&mut stream.usage.input, &value["part"]["tokens"]["input"]);
                    add_observed(
                        &mut stream.usage.cached,
                        &value["part"]["tokens"]["cache"]["read"],
                    );
                    add_observed(&mut stream.usage.output, &value["part"]["tokens"]["output"]);
                    add_observed(
                        &mut stream.usage.reasoning,
                        &value["part"]["tokens"]["reasoning"],
                    );
                    if let Some(cost) = value["part"]["cost"].as_f64() {
                        stream.usage.cost_reported =
                            Some(stream.usage.cost_reported.unwrap_or(0.) + cost);
                        stream.usage.cost_kind = Some("harness_estimate".into());
                    }
                }
                if value["type"] == "error" {
                    stream.terminal = Some(Terminal::Failed);
                    stream.text(&value["error"]["message"]);
                    if value["error"]["type"] == "provider.free-limit"
                        || value["error"]["status"] == 429
                    {
                        stream.terminal = Some(Terminal::Limited);
                        stream.retry = value["error"].get("retryAfterMs").cloned();
                        stream.until = stream
                            .retry
                            .as_ref()
                            .and_then(Value::as_u64)
                            .map(|ms| json!(super::now().saturating_add(ms.div_ceil(1000))));
                    }
                }
            }
        }
    }
    pub fn screen_argv(&self, model: &str, effort: &str, conversation: &str) -> Vec<String> {
        match self.codec {
            Codec::Claude => vec![
                "claude".into(),
                "--model".into(),
                model.into(),
                "--effort".into(),
                effort.into(),
                "--resume".into(),
                conversation.into(),
            ],
            Codec::Local => vec![
                "claude-on".into(),
                model.into(),
                "--effort".into(),
                effort.into(),
                "--resume".into(),
                conversation.into(),
            ],
            Codec::Codex => vec![
                "codex".into(),
                "-m".into(),
                model.into(),
                "-c".into(),
                format!("model_reasoning_effort={}", json!(effort)),
                "resume".into(),
                conversation.into(),
            ],
            Codec::Opencode => vec![
                "opencode".into(),
                "--model".into(),
                model.into(),
                "--session".into(),
                conversation.into(),
            ],
        }
    }
}
fn set_string(dest: &mut Option<String>, value: &Value) {
    if let Some(s) = value.as_str().filter(|s| !s.is_empty()) {
        *dest = Some(s.into());
    }
}
fn add_observed(dest: &mut Option<u64>, value: &Value) {
    if let Some(n) = value.as_u64() {
        *dest = Some(dest.unwrap_or(0).saturating_add(n));
    }
}
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum Activity {
    #[default]
    Other,
    Tool,
    Compaction,
}
#[derive(Default)]
pub struct Stream {
    pub activity: Activity,
    pub tools: BTreeMap<String, String>,
    pub conversation: Option<String>,
    pub terminal: Option<Terminal>,
    pub retry: Option<Value>,
    pub until: Option<Value>,
    pub summary: String,
    pub progress: String,
    pub usage: Usage,
}
impl Stream {
    fn text(&mut self, value: &Value) {
        if let Some(text) = value.as_str().filter(|s| !s.trim().is_empty()) {
            self.summary = text.chars().take(4000).collect();
        }
    }
    fn progress(&mut self, value: &Value) {
        if let Some(text) = value.as_str() {
            self.progress = text
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(160)
                .collect();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::ledger::Access;
    use super::*;
    fn test_run() -> Run {
        serde_json::from_value(json!({"t":1,"task":"12345678-1234-4234-8234-123456789abc","attempt":1,"harness":"codex","model":"synthetic","effort":"low","why":"test","executor":"headless","cwd":Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/router"),"runner_pid":0,"timeout_s":60})).unwrap()
    }
    fn test_task(access: Access, net: bool) -> Task {
        serde_json::from_value(json!({"t":1,"id":"12345678-1234-4234-8234-123456789abc","project":"fixture","goal":"fixture","done":"fixture","brief":"/brief","access":access,"net":net,"by":"person"})).unwrap()
    }
    #[test]
    fn codex_open_with_network_is_truly_unsandboxed() {
        for conversation in [None, Some("previous")] {
            let argv = get("codex")
                .unwrap()
                .argv(
                    &test_run(),
                    &test_task(Access::Open, true),
                    &test_run().cwd,
                    "probe",
                    conversation,
                )
                .unwrap();
            assert!(
                argv.iter()
                    .any(|a| a == "sandbox_mode=\"danger-full-access\""),
                "{argv:?}"
            );
            assert!(!argv.iter().any(|a| a.starts_with("permissions.pctl_run")));
        }
        let argv = get("codex")
            .unwrap()
            .argv(
                &test_run(),
                &test_task(Access::Open, false),
                &test_run().cwd,
                "probe",
                None,
            )
            .unwrap();
        assert!(
            argv.iter()
                .any(|a| a == "permissions.pctl_run.network.enabled=false")
        );
    }
    #[test]
    fn codex_shell_gets_private_temp_for_compilers_and_tmpfile() {
        let argv = get("codex")
            .unwrap()
            .argv(
                &test_run(),
                &test_task(Access::Folder, false),
                &test_run().cwd,
                "probe",
                None,
            )
            .unwrap();
        for key in ["TMPDIR", "TEMP", "TMP"] {
            assert!(
                argv.iter().any(|a| a
                    == &format!(
                        "shell_environment_policy.set.{key}={}",
                        json!(test_run().cwd.join("tmp"))
                    )),
                "{argv:?}"
            );
        }
    }
    #[test]
    fn route_launcher_receives_private_shell_temp_in_its_settings_overlay() {
        let argv = get("claude-on")
            .unwrap()
            .argv(
                &test_run(),
                &test_task(Access::Open, true),
                &test_run().cwd,
                "probe",
                None,
            )
            .unwrap();
        let settings: Value = serde_json::from_str(
            &argv[argv.iter().position(|arg| arg == "--settings").unwrap() + 1],
        )
        .unwrap();
        for key in ["CLAUDE_CODE_TMPDIR", "CLAUDE_TMPDIR"] {
            assert_eq!(settings["env"][key], json!(test_run().cwd.join("tmp")));
        }
    }
}
