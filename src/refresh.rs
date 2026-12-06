//! Observation, and the idle sweep that refreshes what it proposes through the manual refresh.
use crate::{Agent, Core, Registry, Run, backend::ClientActivity, now};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Policy {
    pub enabled: bool,
    pub app_observer: bool,
    pub poll_interval_secs: u64,
    pub idle_for_secs: u64,
    pub quit_timeout_secs: u64,
    pub ready_timeout_secs: u64,
    /// A sweep moves a session only when its pane printed nothing for this long: a working
    /// harness redraws its timer or spinner, a sign independent of the screen rules.
    pub output_quiet_secs: u64,
    /// Resolved absolute executable or script paths, still requiring harness ancestry.
    pub helper_allowlist: Vec<String>,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            enabled: false,
            app_observer: true,
            poll_interval_secs: 60,
            idle_for_secs: 1800,
            quit_timeout_secs: 10,
            ready_timeout_secs: 30,
            output_quiet_secs: 600,
            helper_allowlist: std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .map(|home| Self::installed_helpers(&home))
                .unwrap_or_default(),
        }
    }
}
impl Policy {
    pub fn load() -> Result<Self> {
        let mut p = Self::default();
        if let Some(path) = crate::app::keys::config_path() {
            let text = match fs::read_to_string(path) {
                Ok(s) => s,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(p),
                Err(e) => return Err(e.into()),
            };
            for (key, value) in crate::app::keys::section(&text, "refresh") {
                match key.as_str() {
                    "enabled" => {
                        p.enabled = value
                            .parse()
                            .context("refresh.enabled must be true/false")?
                    }
                    "app_observer" => {
                        p.app_observer = value
                            .parse()
                            .context("refresh.app_observer must be true/false")?
                    }
                    "poll_interval_secs" => {
                        p.poll_interval_secs = value
                            .parse()
                            .with_context(|| format!("invalid refresh.{key}"))?
                    }
                    "idle_for_secs" => {
                        p.idle_for_secs = value
                            .parse()
                            .with_context(|| format!("invalid refresh.{key}"))?
                    }
                    "quit_timeout_secs" => {
                        p.quit_timeout_secs = value
                            .parse()
                            .with_context(|| format!("invalid refresh.{key}"))?
                    }
                    "ready_timeout_secs" => {
                        p.ready_timeout_secs = value
                            .parse()
                            .with_context(|| format!("invalid refresh.{key}"))?
                    }
                    "output_quiet_secs" => {
                        p.output_quiet_secs = value
                            .parse()
                            .with_context(|| format!("invalid refresh.{key}"))?
                    }
                    "helper_allowlist" => p.helper_allowlist = Self::helper_names(&value)?,
                    _ => anyhow::bail!("unknown refresh setting: refresh.{key}"),
                }
            }
        }
        ensure!(
            p.poll_interval_secs > 0,
            "refresh.poll_interval_secs must be positive"
        );
        Ok(p)
    }

    fn helper_names(value: &str) -> Result<Vec<String>> {
        let paths: Vec<String> = serde_json::from_str(value).context(
            "refresh.helper_allowlist must be a single-line array of double-quoted absolute paths",
        )?;
        ensure!(
            paths.len() <= 128,
            "refresh.helper_allowlist exceeds 128 paths"
        );
        ensure!(
            paths
                .iter()
                .all(|path| std::path::Path::new(path).is_absolute()
                    && path.len() <= 4096
                    && !path.chars().any(char::is_control)
                    && !path.contains(['*', '?', '[', ']'])
                    && !path.ends_with(" (deleted)")),
            "refresh.helper_allowlist requires absolute paths without wildcards, controls or a deleted-image suffix"
        );
        Ok(paths
            .into_iter()
            .map(|path| {
                fs::canonicalize(&path)
                    .ok()
                    .and_then(|p| p.to_str().map(str::to_owned))
                    .unwrap_or(path)
            })
            .collect())
    }

    fn installed_helpers(home: &std::path::Path) -> Vec<String> {
        // Capture's installer uses numbered bundles; resolve every installed image, not a
        // borrowed basename anywhere on a caller's PATH.
        let mut installed: Vec<_> = fs::read_dir(home.join(".local/share"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                let version: u64 = name
                    .to_str()?
                    .strip_prefix("memorix-capture")?
                    .parse()
                    .ok()?;
                let image = fs::canonicalize(entry.path().join("bin/memorix-capture")).ok()?;
                image.is_file().then_some((version, image))
            })
            .collect();
        installed.sort_by_key(|(version, _)| *version);
        installed
            .into_iter()
            .filter_map(|(_, path)| path.to_str().map(str::to_owned))
            .collect()
    }
}

#[cfg(test)]
mod helper_policy_tests {
    use super::Policy;

    #[test]
    fn helper_allowlist_is_explicit_and_bounded() {
        let home = tempfile::tempdir().unwrap();
        let helper = home
            .path()
            .join(".local/share/memorix-capture1/bin/memorix-capture");
        std::fs::create_dir_all(helper.parent().unwrap()).unwrap();
        std::fs::write(&helper, "fixture").unwrap();
        assert_eq!(
            Policy::installed_helpers(home.path()),
            [helper.canonicalize().unwrap().to_str().unwrap()]
        );
        let upgraded = home
            .path()
            .join(".local/share/memorix-capture2/bin/memorix-capture");
        std::fs::create_dir_all(upgraded.parent().unwrap()).unwrap();
        std::fs::write(&upgraded, "new helper").unwrap();
        assert_eq!(
            Policy::installed_helpers(home.path()),
            [
                helper.canonicalize().unwrap().to_str().unwrap(),
                upgraded.canonicalize().unwrap().to_str().unwrap()
            ]
        );
        assert_eq!(
            Policy::helper_names(r#"["/opt/tools/capture-watch", "/opt/tools/mcp.worker"]"#)
                .unwrap(),
            ["/opt/tools/capture-watch", "/opt/tools/mcp.worker"]
        );
        assert!(Policy::helper_names("[]").unwrap().is_empty());
        for invalid in [
            r#"["*"]"#,
            r#"["capture"]"#,
            r#"[""]"#,
            r#"["capture\nwork"]"#,
            "capture",
            "['capture']",
        ] {
            assert!(Policy::helper_names(invalid).is_err(), "{invalid}");
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Transition {
    UserPromptSubmit,
    Stop,
    PermissionPrompt,
    #[serde(other)]
    Unknown,
}
impl Transition {
    fn status(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::UserPromptSubmit => "working",
            Self::Stop => "idle",
            Self::PermissionPrompt => "blocked",
        }
    }
    fn event(self) -> &'static str {
        match self {
            Self::Unknown => "unsupported",
            Self::UserPromptSubmit => "UserPromptSubmit",
            Self::Stop => "Stop",
            Self::PermissionPrompt => "Notification(permission_prompt)",
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Foreground {
    transition: Transition,
    revision: u64,
    input_epoch: u64,
    #[serde(default)]
    disagreements: BTreeSet<String>,
}
#[derive(Default)]
pub(crate) struct SessionSignals {
    pub people: BTreeMap<String, std::time::Duration>,
    foreground: BTreeMap<String, Foreground>,
}
impl SessionSignals {
    pub(crate) fn blocks_auto_send(&self, run: &str) -> bool {
        self.foreground
            .get(run)
            .is_some_and(|f| f.transition.status() == "blocked")
    }
}
enum StatusObservation<'a> {
    Screen(&'a str),
    RawClient,
}
pub(crate) struct StatusDecision {
    pub status: &'static str,
    pub source: &'static str,
    pub event: Option<&'static str>,
}
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub(crate) struct Activity {
    run_id: String,
    conversation: Option<String>,
    revision: u64,
    input_epoch: u64,
    queue_epoch: u64,
    last_activity_at: u64,
    #[serde(default)]
    last_person_input: Option<std::time::Duration>,
    instrumented: bool,
    turn_input_epoch: Option<u64>,
    #[serde(default)]
    status_turn_epoch: Option<u64>,
    ready: bool,
    last_hook: Option<String>,
    #[serde(default)]
    foreground: Option<Foreground>,
    background_tasks: Option<usize>,
    session_crons: Option<usize>,
    tools: BTreeSet<String>,
    subagents: BTreeSet<String>,
}
#[derive(Default, Serialize, Deserialize)]
struct State {
    sessions: BTreeMap<String, Activity>,
    projects: BTreeMap<String, Window>,
    /// Agent → the build whose start failed in an idle sweep: not tried again until another.
    #[serde(default)]
    tried: BTreeMap<String, Value>,
}
#[derive(Default, Serialize, Deserialize)]
struct Window {
    #[serde(default)]
    epoch: String,
    cohort: Value,
    since: Option<u64>,
    last_seen: u64,
}
fn increment(n: &mut u64) -> Result<()> {
    *n = n
        .checked_add(1)
        .context("refresh epoch exhausted; observation unavailable")?;
    Ok(())
}
/// Whether Claude Code's hooks speak for this session's run: it is one, or it is a shell and a
/// Claude Code is in its foreground now (the hooks of one that left are not heard).
fn hooked(a: &Agent, run: &Run) -> bool {
    match crate::session::harness(&a.argv) {
        "claude" => true,
        "" => {
            crate::session::is_shell(&a.argv)
                && crate::session::live_harness_pid(a, &run.pid) == "claude"
        }
        _ => false,
    }
}
impl Activity {
    fn status_epoch(&self) -> Option<u64> {
        // Queueing invalidates refresh readiness but is not terminal input.
        self.input_epoch.checked_sub(self.queue_epoch)
    }
    fn foreground(&self) -> Option<&Foreground> {
        self.foreground.as_ref().filter(|f| {
            self.instrumented
                && f.transition != Transition::Unknown
                && self.status_epoch() == Some(f.input_epoch)
        })
    }
    fn bind(&mut self, run: &str) {
        if self.run_id != run {
            *self = Self {
                run_id: run.into(),
                ..Self::default()
            };
        }
    }
    fn event(&mut self, kind: &str, at: u64) -> Result<()> {
        increment(&mut self.revision)?;
        self.last_activity_at = at;
        if ["input", "person_input", "queue", "lifecycle", "launch"].contains(&kind) {
            increment(&mut self.input_epoch)?;
            self.ready = false;
        }
        if kind == "queue" {
            increment(&mut self.queue_epoch)?;
        }
        Ok(())
    }
    fn hook(&mut self, v: &Value, at: u64) -> Result<()> {
        // Claude Code's own agents (empty agent_type) send SubagentStop with no SubagentStart, even after Stop.
        if v["hook_event_name"] == "SubagentStop"
            && v["agent_type"] == ""
            && !v["agent_id"]
                .as_str()
                .is_some_and(|id| self.subagents.contains(id))
        {
            return Ok(());
        }
        self.event("hook", at)?;
        self.ready = false;
        let event = v["hook_event_name"].as_str().unwrap_or("");
        self.last_hook = Some(
            if [
                "SessionStart",
                "UserPromptSubmit",
                "PreToolUse",
                "PostToolUse",
                "PostToolUseFailure",
                "SubagentStart",
                "SubagentStop",
                "Stop",
                "PermissionRequest",
                "Notification",
                "StopFailure",
                "SessionEnd",
            ]
            .contains(&event)
            {
                event
            } else {
                "unsupported"
            }
            .into(),
        );
        match event {
            "SessionStart" => {
                self.foreground = None;
                self.instrumented = true;
                self.turn_input_epoch = None;
                self.status_turn_epoch = None;
                self.tools.clear();
                self.subagents.clear();
            }
            "UserPromptSubmit" => {
                self.event("input", at)?;
                self.turn_input_epoch = Some(self.input_epoch);
                self.status_turn_epoch = self.status_epoch();
            }
            "PreToolUse" | "SubagentStart" => {
                let key = if event == "PreToolUse" {
                    "tool_use_id"
                } else {
                    "agent_id"
                };
                let set = if event == "PreToolUse" {
                    &mut self.tools
                } else {
                    &mut self.subagents
                };
                if let Some(id) = v[key].as_str().filter(|s| !s.is_empty() && s.len() <= 128) {
                    if set.len() < 256 {
                        set.insert(id.into());
                    } else {
                        self.instrumented = false;
                    }
                } else {
                    self.instrumented = false;
                }
            }
            "PostToolUse" | "PostToolUseFailure" | "SubagentStop" => {
                let key = if event == "SubagentStop" {
                    "agent_id"
                } else {
                    "tool_use_id"
                };
                let set = if event == "SubagentStop" {
                    &mut self.subagents
                } else {
                    &mut self.tools
                };
                if !v[key].as_str().is_some_and(|id| set.remove(id)) {
                    self.instrumented = false;
                }
            }
            "Stop" => {
                self.background_tasks = v["background_tasks"].as_array().map(Vec::len);
                self.session_crons = v["session_crons"].as_array().map(Vec::len);
                let empty = |key: &str| v[key].as_array().is_some_and(Vec::is_empty);
                self.ready = self.instrumented
                    && self.turn_input_epoch == Some(self.input_epoch)
                    && self.tools.is_empty()
                    && self.subagents.is_empty()
                    && empty("background_tasks")
                    && empty("session_crons")
                    && v["stop_hook_active"] == false;
            }
            "StopFailure" | "SessionEnd" => self.foreground = None,
            "PermissionRequest" | "Notification" => {}
            _ => {
                self.instrumented = false;
            }
        }
        let transition = match event {
            "UserPromptSubmit" => Some(Transition::UserPromptSubmit),
            "Stop"
                if v["stop_hook_active"] == false
                    && self.subagents.is_empty()
                    && self.status_turn_epoch.is_some()
                    && self.status_turn_epoch == self.status_epoch() =>
            {
                Some(Transition::Stop)
            }
            "Notification" if v["notification_type"] == "permission_prompt" => {
                Some(Transition::PermissionPrompt)
            }
            _ => None,
        };
        if let Some((transition, input_epoch)) = transition
            .filter(|_| self.instrumented)
            .zip(self.status_epoch())
        {
            self.foreground = Some(Foreground {
                transition,
                revision: self.revision,
                input_epoch,
                disagreements: BTreeSet::new(),
            });
        } else if event == "Stop"
            || (matches!(event, "PreToolUse" | "PostToolUse" | "PostToolUseFailure")
                && self
                    .foreground()
                    .is_some_and(|f| f.transition != Transition::UserPromptSubmit))
        {
            // Stop continuations and tool progress can make a prior idle/permission witness stale.
            self.foreground = None;
        }
        Ok(())
    }
}
impl Window {
    fn update(&mut self, cohort: Value, clear: bool, at: u64, policy: &Policy) -> u64 {
        let continuous = at
            .checked_sub(self.last_seen)
            .is_some_and(|gap| u128::from(gap) <= u128::from(policy.poll_interval_secs) * 2);
        if !clear {
            self.epoch = crate::id();
            self.since = None;
        } else if self.cohort != cohort || !continuous || self.since.is_none() {
            self.epoch = crate::id();
            self.since = Some(at);
        }
        self.cohort = cohort;
        self.last_seen = at;
        self.since.and_then(|s| at.checked_sub(s)).unwrap_or(0)
    }
}
impl Core {
    /// How many inputs PCTL has typed into the session's current run (0 for a run it has not seen).
    pub(crate) fn input_epoch(&self, agent: &str, run: &str) -> Result<u64> {
        Ok(self
            .refresh_state()?
            .sessions
            .get(agent)
            .filter(|a| a.run_id == run)
            .map_or(0, |a| a.input_epoch))
    }
    /// Queue admission is not an intervening terminal write.
    pub(crate) fn paste_epoch(&self, agent: &str, run: &str) -> Result<u64> {
        Ok(self
            .refresh_state()?
            .sessions
            .get(agent)
            .filter(|a| a.run_id == run)
            .map_or(0, |a| a.input_epoch.saturating_sub(a.queue_epoch)))
    }
    fn refresh_state(&self) -> Result<State> {
        let path = self.state.join("refresh-observe.json");
        match fs::metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(e.into()),
            Ok(m) => {
                ensure!(
                    m.len() <= 2 * 1024 * 1024,
                    "refresh observation capacity exceeded"
                );
                Ok(serde_json::from_slice(&fs::read(path)?)?)
            }
        }
    }
    fn save_refresh_state(&self, mut s: State, r: &Registry) -> Result<()> {
        s.sessions
            .retain(|id, _| r.agents.iter().any(|a| &a.id == id));
        s.projects
            .retain(|id, _| r.projects.iter().any(|p| &p.id == id));
        s.tried.retain(|id, _| r.agents.iter().any(|a| &a.id == id));
        ensure!(
            serde_json::to_vec(&s)?.len() <= 2 * 1024 * 1024,
            "refresh observation capacity exceeded"
        );
        crate::atomic_json(&self.state.join("refresh-observe.json"), &s)
    }
    /// Caller holds the registry lock. Record intent before a key/queue side effect.
    pub(crate) fn refresh_event_locked(
        &self,
        r: &Registry,
        agent: &str,
        run: &str,
        kind: &str,
    ) -> Result<()> {
        ensure!(
            r.runs.iter().any(|x| x.agent_id == agent && x.id == run),
            "stale_run: activity belongs to another run"
        );
        let mut state = self.refresh_state()?;
        let a = state.sessions.entry(agent.into()).or_default();
        a.bind(run);
        if kind == "launch" {
            a.conversation = r
                .agents
                .iter()
                .find(|a| a.id == agent)
                .and_then(|a| a.conversation.clone());
        }
        let before = a.foreground().map(|f| f.transition);
        a.event(kind, now())?;
        if kind == "person_input" {
            a.last_person_input =
                Some(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?);
        }
        let changed = before != a.foreground().map(|f| f.transition);
        self.save_refresh_state(state, r)?;
        if changed {
            self.status_changed()?;
        }
        Ok(())
    }
    fn status_changed(&self) -> Result<()> {
        // This is only a wake hint; the authoritative refresh record was already synced.
        Ok(crate::atomic::write(
            &self.state.join("hook-status.json"),
            &serde_json::to_vec(&json!({"revision":crate::id()}))?,
            0o600,
            crate::atomic::Flush::No,
        )?)
    }
    pub(crate) fn refresh_pane_input(&self, pane: &str, run: &str) -> Result<bool> {
        self.refresh_pane_activity(pane, run, true)
    }
    pub(crate) fn refresh_pane_activity(
        &self,
        pane: &str,
        run: &str,
        typing: bool,
    ) -> Result<bool> {
        let _lock = self.lock()?;
        let r = self.registry()?;
        let Some(record) = r.runs.iter().find(|r| r.pane == pane && r.id == run) else {
            return Ok(false);
        };
        self.refresh_event_locked(
            &r,
            &record.agent_id,
            run,
            if typing { "person_input" } else { "input" },
        )?;
        Ok(true)
    }
    pub(crate) fn person_inputs(&self, r: &Registry) -> BTreeMap<String, std::time::Duration> {
        self.session_signals(r).people
    }
    pub(crate) fn session_signals(&self, r: &Registry) -> SessionSignals {
        let clients = self.backend().client_activity().ok();
        self.signals_with_activity(r, clients.as_deref())
    }
    pub(crate) fn session_signals_with_clients(
        &self,
        r: &Registry,
        clients: &str,
    ) -> SessionSignals {
        self.signals_with_activity(r, Some(&ClientActivity::parse(clients)))
    }
    fn signals_with_activity(
        &self,
        r: &Registry,
        clients: Option<&[ClientActivity]>,
    ) -> SessionSignals {
        let state = self.refresh_state();
        let mut signals = SessionSignals::default();
        for run in &r.runs {
            let activity = state
                .as_ref()
                .ok()
                .and_then(|s| s.sessions.get(&run.agent_id))
                .filter(|a| a.run_id == run.id);
            if let Some(last) = activity.and_then(|a| a.last_person_input) {
                signals.people.insert(run.id.clone(), last);
            }
            if clients.is_some()
                && let Some(a) = r
                    .agents
                    .iter()
                    .find(|a| a.id == run.agent_id && hooked(a, run))
                && let Some(activity) = activity.filter(|s| {
                    s.conversation.is_some()
                        && (s.conversation == a.conversation || crate::session::is_shell(&a.argv))
                })
                && let Some(foreground) = activity.foreground()
            {
                signals
                    .foreground
                    .insert(run.id.clone(), foreground.clone());
            }
        }
        // Raw clients have no recorded input epoch. Control clients are observers.
        for client in clients.unwrap_or_default() {
            for run in r.runs.iter().filter(|r| r.pane == client.pane) {
                if let Some(foreground) = signals.foreground.remove(&run.id) {
                    let _ =
                        self.observe_foreground(&run.id, &foreground, StatusObservation::RawClient);
                }
                if let Some(seconds) = client.seconds {
                    let last = std::time::Duration::from_secs(seconds.saturating_add(1));
                    let value = signals.people.entry(run.id.clone()).or_insert(last);
                    *value = (*value).max(last);
                }
            }
        }
        for run in &r.runs {
            if let Some(a) = r.agents.iter().find(|a| a.id == run.agent_id)
                && self.live_harness(a) == "hermes"
            {
                match crate::tellq::observe_hermes_input(
                    &self.state,
                    &a.name,
                    &run.id,
                    signals.people.get(&run.id).copied(),
                ) {
                    Ok(Some(last)) => {
                        signals.people.insert(run.id.clone(), last);
                    }
                    Ok(None) => {}
                    Err(_) => {
                        let _ = crate::tellq::revoke_composer(&self.state, &a.name, &run.id);
                        if let Ok(now) =
                            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                        {
                            signals.people.insert(run.id.clone(), now);
                        }
                    }
                }
            }
        }
        signals
    }
    pub(crate) fn harness_status(
        &self,
        run: &str,
        screen: &'static str,
        signals: &SessionSignals,
    ) -> StatusDecision {
        if let Some(foreground) = signals.foreground.get(run) {
            if foreground.transition.status() != screen
                && !foreground.disagreements.contains(screen)
            {
                let _ = self.observe_foreground(run, foreground, StatusObservation::Screen(screen));
            }
            // A visible human decision is a veto, never cleared by an earlier native transition.
            if screen != "blocked" {
                return StatusDecision {
                    status: foreground.transition.status(),
                    source: "claude_hook",
                    event: Some(foreground.transition.event()),
                };
            }
        }
        StatusDecision {
            status: screen,
            source: "screen",
            event: None,
        }
    }
    fn observe_foreground(
        &self,
        run: &str,
        expected: &Foreground,
        observation: StatusObservation<'_>,
    ) -> Result<()> {
        if let StatusObservation::Screen(screen) = observation {
            ensure!(
                ["idle", "working", "blocked", "unknown"].contains(&screen),
                "unknown screen status"
            );
        }
        // Refresh proposals can already hold this lock; retry diagnostics on a later read.
        let Some(_lock) = self.try_lock()? else {
            return Ok(());
        };
        let r = self.registry()?;
        let Some(record) = r.runs.iter().find(|r| r.id == run) else {
            return Ok(());
        };
        let Some(agent) = r
            .agents
            .iter()
            .find(|a| a.id == record.agent_id && hooked(a, record))
        else {
            return Ok(());
        };
        let shell = crate::session::is_shell(&agent.argv);
        let mut state = self.refresh_state()?;
        let Some(activity) = state
            .sessions
            .get_mut(&record.agent_id)
            .filter(|a| a.run_id == run && (shell || a.conversation == agent.conversation))
        else {
            return Ok(());
        };
        if !activity.foreground().is_some_and(|f| {
            f.revision == expected.revision && f.input_epoch == expected.input_epoch
        }) {
            return Ok(());
        }
        match observation {
            StatusObservation::RawClient => {
                // Unknown raw input must not resurrect an earlier witness after detachment.
                activity.foreground = None;
                self.save_refresh_state(state, &r)?;
                self.status_changed()?;
                self.audit(
                    "status_witness_invalidated",
                    run,
                    "raw client observed; screen fallback",
                )
            }
            StatusObservation::Screen(screen) => {
                let Some(foreground) = activity.foreground.as_mut() else {
                    return Ok(());
                };
                if !foreground.disagreements.insert(screen.into()) {
                    return Ok(());
                }
                self.audit("status_disagreement",run,&json!({"hook":expected.transition.event(),"hook_revision":expected.revision,"hook_status":expected.transition.status(),"screen_status":screen}).to_string())?;
                self.save_refresh_state(state, &r)
            }
        }
    }

    pub(crate) fn person_typing(&self, r: &Registry) -> BTreeSet<String> {
        let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        self.person_inputs(r)
            .into_iter()
            .filter_map(|(run, last)| {
                at.as_ref()
                    .map_or(true, |at| crate::composing::recent(last, *at))
                    .then_some(run)
            })
            .collect()
    }
    pub fn session_refresh_hook(&self, input: &str) -> Result<()> {
        crate::action::Actor::from_env(self).require_session(self)?;
        let (Ok(agent), Ok(run)) = (std::env::var("PCTL_AGENT_ID"), std::env::var("PCTL_RUN_ID"))
        else {
            return Ok(());
        };
        let v: Value = serde_json::from_str(input)?;
        let _lock = self.lock()?;
        let r = self.registry()?;
        let Some(a) = r.agents.iter().find(|a| a.id == agent) else {
            return Ok(());
        };
        let Some(record) = r.runs.iter().find(|x| x.agent_id == agent && x.id == run) else {
            return Ok(());
        };
        if !hooked(a, record) {
            return Ok(());
        }
        // A shell session has no conversation of its own: the one of the Claude Code a person
        // started in it, while it is in the foreground (a new one starts the record again).
        let shell = crate::session::is_shell(&a.argv);
        if !shell
            && (a.conversation.is_none() || v["session_id"].as_str() != a.conversation.as_deref())
        {
            return Ok(());
        }
        let mut state = self.refresh_state()?;
        let activity = state.sessions.entry(agent).or_default();
        activity.bind(&run);
        if shell {
            let Some(id) = v["session_id"].as_str().filter(|s| !s.is_empty()) else {
                return Ok(());
            };
            if activity.conversation.as_deref() != Some(id) {
                *activity = Activity {
                    run_id: run.clone(),
                    conversation: Some(id.into()),
                    ..Activity::default()
                };
            }
        } else if activity.conversation.is_none() || activity.conversation != a.conversation {
            return Ok(());
        }
        let before = activity.foreground().map(|f| f.transition);
        activity.hook(&v, now())?;
        let stopped = v["hook_event_name"] == "Stop"
            && activity
                .foreground()
                .is_some_and(|f| f.transition == Transition::Stop);
        let changed = before != activity.foreground().map(|f| f.transition);
        self.save_refresh_state(state, &r)?;
        crate::tellq::turn_hook(&self.state, &run, &v, stopped)?;
        if changed {
            self.status_changed()?;
        }
        Ok(())
    }
    /// Advisory revalidation only; this never activates a reservation or grants permission to stop.
    pub fn session_refresh_proposal_valid(&self, proposal: &Value) -> Result<bool> {
        let _lock = self.lock()?;
        let r = self.registry()?;
        self.refresh_proposal_valid_locked(&r, proposal, &Policy::load()?)
    }
    fn refresh_proposal_valid_locked(
        &self,
        r: &Registry,
        proposal: &Value,
        policy: &Policy,
    ) -> Result<bool> {
        if proposal["server_instance"] != r.server_instance || proposal["active"] != false {
            return Ok(false);
        }
        let Some(project) = proposal["project_id"].as_str() else {
            return Ok(false);
        };
        let state = self.refresh_state()?;
        let Some(window) = state.projects.get(project) else {
            return Ok(false);
        };
        let at = now();
        if window.epoch.is_empty()
            || proposal["project_epoch"] != window.epoch
            || !at
                .checked_sub(window.last_seen)
                .is_some_and(|gap| u128::from(gap) <= u128::from(policy.poll_interval_secs) * 2)
            || !window
                .since
                .and_then(|s| at.checked_sub(s))
                .is_some_and(|age| age >= policy.idle_for_secs)
        {
            return Ok(false);
        }
        let Some(saved) = window.cohort.as_array() else {
            return Ok(false);
        };
        if r.agents.iter().filter(|a| a.project_id == project).count() != saved.len() {
            return Ok(false);
        }
        let views = self.session_observations(r)?;
        let clients = self.backend().raw_client_sessions()?;
        let sessions = self.backend().session_attachments()?;
        for row in saved {
            let Some(a) = r
                .agents
                .iter()
                .find(|a| row["agent"] == a.id && a.project_id == project)
            else {
                return Ok(false);
            };
            let run = r.runs.iter().find(|r| r.agent_id == a.id);
            let activity = state
                .sessions
                .get(&a.id)
                .filter(|act| run.is_none_or(|r| act.run_id == r.id));
            if row["run"] != json!(run.map(|r| &r.id))
                || row["activity"] != serde_json::to_value(activity)?
                || row["protected"] != a.protected
                || row["queue"]
                    != crate::tellq::observation(&self.state, &a.name, run.map(|r| r.id.as_str()))?
            {
                return Ok(false);
            }
            let view = views
                .iter()
                .find(|v| v["agent_id"] == a.id)
                .context("missing observation")?;
            if view["status"] != row["status"]
                || view["swap_blockers"].as_array().is_none_or(|bs| {
                    bs.iter()
                        .any(|b| b == "app_visible" || b == "app_visibility_unknown")
                })
            {
                return Ok(false);
            }
            if let Some(run) = run {
                let attached = sessions
                    .iter()
                    .find(|s| s.session == run.session)
                    .map(|s| s.last_attached.as_str());
                if clients.contains(&run.session) || row["attached"] != json!(attached) {
                    return Ok(false);
                }
            }
            if proposal["agent_id"] == a.id
                && (view["swap_blockers"]
                    .as_array()
                    .is_none_or(|b| !b.is_empty())
                    || !activity.is_some_and(|activity| {
                        activity.ready
                            && activity.conversation.is_some()
                            && activity.conversation == a.conversation
                    })
                    || proposal["input_epoch"] != json!(activity.map(|a| a.input_epoch))
                    || proposal["queue_epoch"] != json!(activity.map(|a| a.queue_epoch))
                    || proposal["conversation"] != json!(a.conversation)
                    || proposal["run_id"] != view["run_id"]
                    || proposal["target_build"] != view["installed_build"]
                    || a.protected)
            {
                return Ok(false);
            }
        }
        Ok(saved.iter().any(|a| a["agent"] == proposal["agent_id"]))
    }
    /// Dry-run only. Persist observations, never reserve input, deliver messages or call refresh.
    pub fn session_refresh_idle_dry_run(&self) -> Result<Value> {
        self.rest_observation(None)
    }
    /// Refresh each session the observation proposes, one by one through the manual refresh,
    /// each rechecked under the lock against what was observed. A failed start is not tried again
    /// for the same build.
    pub fn session_refresh_idle(&self) -> Result<Value> {
        self.session_refresh_idle_while("cli", &|| true)
    }
    /// The sweep, asking `go` before each session: a leaving app stops after the one in progress.
    /// `producer` says what runs it: `app_observer` (the app's 60 s poll, acting as the owner's
    /// automation) or `cli` (a caller of `session refresh --idle`, who stays the actor).
    pub fn session_refresh_idle_while(
        &self,
        producer: &str,
        go: &dyn Fn() -> bool,
    ) -> Result<Value> {
        let policy = Policy::load()?;
        let _acting = (producer == "app_observer")
            .then(|| {
                crate::action::Acting::set(&crate::action::Actor::Auto {
                    rule: "refresh_observer",
                })
            })
            .or_else(|| crate::action::Acting::caller_if_none(self));
        let trigger = json!({"producer":producer,"pid":std::process::id(),"policy":&policy});
        ensure!(
            policy.enabled,
            "refresh_disabled: sessions move by themselves only with `[refresh] enabled = true` in config.toml; `session refresh --idle --dry-run` shows what would move"
        );
        let seen = self.rest_observation(None)?;
        let proposed = seen["would_swap"].as_array().context("missing proposals")?;
        let (mut moved, mut failed, mut waits) = (vec![], vec![], vec![]);
        for p in proposed {
            let name = p["name"].as_str().context("missing name")?;
            let res = &p["reservation"];
            let agent = res["agent_id"].as_str().context("missing agent")?;
            if !go() {
                waits.push(json!({"name":name,"reason":"app leaving"}));
                continue;
            }
            if self.refresh_state()?.tried.get(agent) == Some(&res["target_build"]) {
                waits.push(json!({"name":name,"reason":"failed before"}));
                continue;
            }
            match self.refresh_with(
                name,
                &|r, a, before| self.as_observed(r, a, before, res, policy.output_quiet_secs),
                trigger.clone(),
            ) {
                Ok((receipt, true)) => {
                    let ok = receipt["outcome"] == "refreshed";
                    self.remember_try(agent, (!ok).then(|| res["target_build"].clone()))?;
                    if ok {
                        moved.push(json!({"name":name,"to":build_label(&res["target_build"])}));
                    } else {
                        failed.push(json!({"name":name,"receipt":receipt}));
                    }
                }
                // Changed since it was observed: the next sweep looks again.
                Ok((_, false)) | Err(_) => waits.push(json!({"name":name,"reason":"changed"})),
            }
        }
        for s in seen["projects"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p["sessions"].as_array())
            .flatten()
        {
            if s["stale"] == true && !proposed.iter().any(|p| p["name"] == s["name"]) {
                let reasons = s["reasons"].as_array().map_or(&[][..], Vec::as_slice);
                waits.push(json!({"name":s["name"],"reason":wait_reason(reasons)}));
            }
        }
        let summary = summary(&moved, failed.len(), &waits);
        Ok(
            json!({"version":crate::VERSION,"moved":moved,"failed":failed,"waits":waits,
            "summary":summary,"observed_at":seen["observed_at"]}),
        )
    }
    /// Under the registry lock: the session is still the one observed, with no input, tell or
    /// draft since.
    fn as_observed(
        &self,
        r: &Registry,
        a: &Agent,
        before: &Value,
        res: &Value,
        output_quiet_secs: u64,
    ) -> Result<()> {
        ensure!(
            before["run_id"] == res["run_id"]
                && a.conversation.as_deref() == res["conversation"].as_str(),
            "changed since observation: run or conversation"
        );
        ensure!(
            before["composing"] != true,
            "changed since observation: composing"
        );
        ensure!(
            idle_seen(&a.argv, before),
            "changed since observation: idle unconfirmed"
        );
        let state = self.refresh_state()?;
        let act = state.sessions.get(&a.id);
        ensure!(
            json!(act.map(|x| x.input_epoch)) == res["input_epoch"]
                && json!(act.map(|x| x.queue_epoch)) == res["queue_epoch"],
            "changed since observation: input or tell"
        );
        let run = before["run_id"].as_str();
        let q = crate::tellq::observation(&self.state, &a.name, run)?;
        if q["pending"] != 0 || q["unresolved"] != false {
            bail!(
                "changed since observation: tell pending: {}",
                crate::tellq::hold_line(&self.state, &a.name, run)?.unwrap_or_default()
            );
        }
        ensure!(
            res["server_instance"] == r.server_instance.as_str(),
            "changed since observation: server"
        );
        // Check again whether a person attached a terminal.
        let run = r
            .runs
            .iter()
            .find(|x| x.agent_id == a.id)
            .context("no current run")?;
        ensure!(
            !self.backend().raw_client_sessions()?.contains(&run.session),
            "changed since observation: terminal attached"
        );
        if let Some(reason) = output_hold(&self.pane_quiet(), &run.pane, output_quiet_secs) {
            bail!("changed since observation: {reason}");
        }
        Ok(())
    }
    fn remember_try(&self, agent: &str, failed: Option<Value>) -> Result<()> {
        let _lock = self.lock()?;
        let r = self.registry()?;
        let mut state = self.refresh_state()?;
        match failed {
            Some(build) => state.tried.insert(agent.into(), build),
            None => state.tried.remove(agent),
        };
        self.save_refresh_state(state, &r)
    }
    pub(crate) fn rest_observation(&self, idle_for_secs: Option<u64>) -> Result<Value> {
        use std::os::unix::fs::OpenOptionsExt;
        let sweep = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(self.state.join("refresh-observe.lock"))?;
        fs2::FileExt::try_lock_exclusive(&sweep).context("refresh observation already running")?;
        let mut policy = Policy::load()?;
        // A job's rest reads the same cohort; the holds that only make a stop safe (the output
        // window, an unconfirmed Codex/OpenCode idle) are for refresh alone.
        let swap = idle_for_secs.is_none();
        if let Some(seconds) = idle_for_secs {
            policy.idle_for_secs = seconds;
            policy.poll_interval_secs = policy.poll_interval_secs.max(300);
        }
        let r = self.registry()?;
        let views = self.session_observations(&r)?;

        let clients = self.backend().raw_client_sessions().ok();
        let quiet = if swap {
            self.pane_quiet()
        } else {
            Default::default()
        };
        let sessions = self.backend().session_attachments().ok();
        // Screen/PATH reads do not hold up typing; accept the sample only on the same registry.
        let _lock = self.lock()?;
        ensure!(
            self.registry()? == r,
            "registry changed during observation; repeat the dry-run"
        );
        let mut state = self.refresh_state()?;
        let at = now();
        let mut projects = Vec::new();
        let mut would_swap = Vec::new();
        for p in &r.projects {
            let mut reasons = BTreeSet::new();
            let mut cohort = Vec::new();
            let mut members = Vec::new();
            let mut live = 0;
            for a in r.agents.iter().filter(|a| a.project_id == p.id) {
                let view = views
                    .iter()
                    .find(|v| v["agent_id"] == a.id)
                    .context("missing session observation")?;
                let run = r.runs.iter().find(|x| x.agent_id == a.id);
                let activity = state
                    .sessions
                    .get(&a.id)
                    .filter(|act| run.is_none_or(|run| act.run_id == run.id));
                let queue =
                    crate::tellq::observation(&self.state, &a.name, run.map(|r| r.id.as_str()));
                let mut held = Vec::new();
                if let Some(run) = run {
                    live += 1;
                    if view["status"] != "idle" {
                        held.push(format!(
                            "status:{}",
                            view["status"].as_str().unwrap_or("unknown")
                        ));
                    }
                    match &clients {
                        Some(c) if c.contains(&run.session) => {
                            held.push("raw_client_attached".into())
                        }
                        None => held.push("raw_clients_unknown".into()),
                        _ => {}
                    }
                    if crate::session::harness(&a.argv) == "claude"
                        && !activity.is_some_and(|activity| {
                            activity.ready
                                && activity.conversation.is_some()
                                && activity.conversation == a.conversation
                        })
                    {
                        // No hook ever came from this run (hooks off, e.g. --restricted): the session stays
                        // manual, and the project is judged on the screen evidence used for other harnesses.
                        held.push(
                            if activity.is_none_or(|act| act.last_hook.is_none()) {
                                "hooks_unobserved"
                            } else {
                                "readiness_unknown"
                            }
                            .into(),
                        );
                    }
                    for b in view["swap_blockers"]
                        .as_array()
                        .context("missing swap blockers")?
                    {
                        if b == "app_visible" || b == "app_visibility_unknown" {
                            held.push(b.as_str().unwrap_or("visibility_unknown").into());
                        }
                    }
                }
                if view["composing"] == true {
                    held.push("composing".into());
                }
                if swap && !idle_seen(&a.argv, view) {
                    held.push("idle_unconfirmed".into());
                }
                if swap
                    && let Some(run) = run
                    && let Some(reason) = output_hold(&quiet, &run.pane, policy.output_quiet_secs)
                {
                    held.push(reason.into());
                }
                match &queue {
                    Ok(q) if q["pending"] != 0 || q["unresolved"] != false => {
                        held.push("tell_pending_or_unresolved".into())
                    }
                    Err(_) => held.push("tell_queue_unknown".into()),
                    _ => {}
                }
                for reason in held.iter().filter(|r| *r != "hooks_unobserved") {
                    reasons.insert(format!("{}:{reason}", a.name));
                }
                let attached = run.and_then(|run| {
                    sessions
                        .as_ref()?
                        .iter()
                        .find(|s| s.session == run.session)
                        .map(|s| s.last_attached.clone())
                });
                if run.is_some() && attached.is_none() {
                    reasons.insert(format!("{}:session_activity_unknown", a.name));
                }
                cohort.push(json!({"agent":a.id,"run":run.map(|r| &r.id),"activity":activity,"protected":a.protected,
                    "queue":queue.as_ref().ok(),"attached":attached,"status":view["status"]}));
                members.push((a, view, activity.cloned(), held));
            }
            if live == 0 {
                reasons.insert("no_live_sessions".into());
            }
            let cohort = json!(cohort);
            let window = state.projects.entry(p.id.clone()).or_default();
            let idle = window.update(cohort.clone(), reasons.is_empty(), at, &policy);
            if reasons.is_empty() && idle < policy.idle_for_secs {
                reasons.insert("idle_window_incomplete".into());
            }
            let eligible = reasons.is_empty();
            let mut entries = Vec::new();
            for (a, view, activity, mut held) in members {
                if !eligible {
                    held.push("project_not_idle".into());
                }
                for reason in view["swap_blockers"]
                    .as_array()
                    .context("missing swap blockers")?
                {
                    held.push(reason.as_str().unwrap_or("unknown_blocker").into());
                }
                held.sort();
                held.dedup();
                // A proposal is evidence at this read, never an active reservation or future permission.
                let reservation = json!({"server_instance":r.server_instance,"project_id":p.id,
                    "agent_id":a.id,"run_id":view["run_id"],"conversation":a.conversation,
                    "input_epoch":activity.as_ref().map(|a| a.input_epoch),"queue_epoch":activity.as_ref().map(|a| a.queue_epoch),
                    "project_epoch":window.epoch,"target_build":view["installed_build"],"active":false});
                if held.is_empty() {
                    would_swap.push(json!({"name":a.name,"reservation":reservation}));
                }
                entries.push(json!({"name":a.name,"run_id":view["run_id"],"conversation":a.conversation,
                    "harness":crate::session::harness(&a.argv),"status":view["status"],"stale":view["stale"],
                    "running_build":view["running_build"],"installed_build":view["installed_build"],
                    "readiness":activity,"reasons":held}));
            }
            projects.push(json!({"name":p.name,"project_id":p.id,"idle_seconds":idle,"required_idle_seconds":policy.idle_for_secs,
                "eligible":eligible,"reasons":reasons,"sessions":entries}));
        }
        self.save_refresh_state(state, &r)?;
        Ok(
            json!({"version":crate::VERSION,"dry_run":true,"execution_supported":policy.enabled,"policy":policy,"observed_at":at,
            "would_swap":would_swap,"projects":projects}),
        )
    }
}

/// What a build is called in a status line: the version folder or file Claude Code and Codex
/// install it as (`versions/2.1.310`, `releases/0.164.0-aarch64-apple-darwin/bin/codex`), else
/// its file name.
fn build_label(build: &Value) -> String {
    let path = std::path::Path::new(build["resolved_path"].as_str().unwrap_or_default());
    let version = path.iter().rev().filter_map(|c| c.to_str()).find(|c| {
        c.split(['-', '+']).next().is_some_and(|v| {
            v.contains('.')
                && v.split('.')
                    .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
    });
    match version {
        Some(v) => v.split(['-', '+']).next().unwrap_or(v).into(),
        None => path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("?")
            .into(),
    }
}
/// Codex and OpenCode are idle for a sweep only on a positive sign, their input box seen and
/// empty; a screen where no busy rule matched is not enough. (Claude Code needs a finished turn.)
/// Codex also draws its empty box while it works: `output_hold` covers what its rules miss.
fn idle_seen(argv: &[String], view: &Value) -> bool {
    !matches!(crate::session::harness(argv), "codex" | "opencode")
        || view["status"] != "idle"
        || view["input_empty"] == true
}
/// Why a pane's recent output holds it: it printed within `secs`, or its last output is unknown.
fn output_hold(
    quiet: &std::collections::HashMap<String, u64>,
    pane: &str,
    secs: u64,
) -> Option<&'static str> {
    match quiet.get(pane) {
        _ if secs == 0 => None,
        Some(q) if *q >= secs => None,
        Some(_) => Some("output_recent"),
        None => Some("output_unknown"),
    }
}
/// The first reason a stale session waits, in the words of the app's status line.
fn wait_reason(reasons: &[Value]) -> String {
    let reasons: Vec<&str> = reasons.iter().filter_map(Value::as_str).collect();
    if let Some(status) = reasons.iter().find_map(|r| r.strip_prefix("status:")) {
        return status.into();
    }
    // By prefix, in order: what the person can act on first, the project's quiet window last.
    const WORDS: [(&str, &str); 16] = [
        ("protected", "protected"),
        ("app_visible", "viewer needs update"),
        ("app_visibility_unknown", "viewer unknown"),
        ("tell_", "tell"),
        ("composing", "draft"),
        ("readiness_unknown", "draft"),
        ("idle_unconfirmed", "idle unconfirmed"),
        ("output_recent", "output recent"),
        ("output_unknown", "output unknown"),
        ("pane_", "background work"),
        ("raw_client", "terminal attached"),
        ("hooks_unobserved", "no hooks"),
        ("conversation_", "conversation"),
        ("harness_not_verified", "harness"),
        ("idle_window_incomplete", "project busy"),
        ("project_not_idle", "project busy"),
    ];
    WORDS
        .iter()
        .find(|(prefix, _)| reasons.iter().any(|r| r.starts_with(prefix)))
        .map_or_else(
            || reasons.first().copied().unwrap_or("unknown").into(),
            |(_, word)| (*word).into(),
        )
}
/// `↑ moved 3 to 2.1.310 · 2 wait: working`; nothing when no session is stale.
fn summary(moved: &[Value], failed: usize, waits: &[Value]) -> Option<String> {
    let count = |items: &mut dyn Iterator<Item = String>| {
        let mut n = BTreeMap::<String, usize>::new();
        for i in items {
            *n.entry(i).or_default() += 1;
        }
        n
    };
    let mut parts = vec![];
    let to = count(
        &mut moved
            .iter()
            .map(|m| m["to"].as_str().unwrap_or("?").to_string()),
    );
    if !to.is_empty() {
        let to: Vec<_> = to.iter().map(|(b, n)| format!("{n} to {b}")).collect();
        parts.push(format!("moved {}", to.join(", ")));
    }
    if failed > 0 {
        parts.push(format!("{failed} failed"));
    }
    for (why, n) in count(
        &mut waits
            .iter()
            .map(|w| w["reason"].as_str().unwrap_or("?").to_string()),
    ) {
        parts.push(format!("{n} wait: {why}"));
    }
    (!parts.is_empty()).then(|| format!("↑ {}", parts.join(" · ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn labels_name_the_installed_version() {
        let label = |p: &str| build_label(&json!({"resolved_path":p}));
        assert_eq!(label("/h/.local/share/claude/versions/2.1.310"), "2.1.310");
        assert_eq!(
            label("/h/.codex/packages/standalone/releases/0.164.0-aarch64-apple-darwin/bin/codex"),
            "0.164.0"
        );
        assert_eq!(label("/h/.opencode/bin/opencode"), "opencode");
        assert_eq!(
            summary(
                &[
                    json!({"to":"2.1.310"}),
                    json!({"to":"2.1.310"}),
                    json!({"to":"0.164.0"})
                ],
                0,
                &[json!({"reason":"working"}), json!({"reason":"working"})]
            )
            .unwrap(),
            "↑ moved 1 to 0.164.0, 2 to 2.1.310 · 2 wait: working"
        );
        assert_eq!(summary(&[], 0, &[]), None);
        assert_eq!(
            wait_reason(&[json!("app_visible"), json!("status:working")]),
            "working"
        );
        assert_eq!(
            wait_reason(&[json!("project_not_idle"), json!("composing")]),
            "draft"
        );
    }
    #[test]
    fn stale_bridge_input_retains_the_false_result_contract() {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "missing-tmux".into()).unwrap();
        assert!(!core.refresh_pane_input("%0", "old").unwrap());
        assert!(!core.state.join("refresh-observe.json").exists());
    }
    #[test]
    fn readiness_requires_complete_bound_events_and_empty_task_fields() {
        let mut a = Activity::default();
        a.bind("run");
        let hook = |event| json!({"hook_event_name":event});
        a.hook(&hook("SessionStart"), 1).unwrap();
        a.hook(&hook("UserPromptSubmit"), 2).unwrap();
        let stop = json!({"hook_event_name":"Stop","background_tasks":[],"session_crons":[],"stop_hook_active":false});
        a.hook(&stop, 3).unwrap();
        assert!(a.ready);
        a.event("input", 4).unwrap();
        a.hook(&stop, 5).unwrap();
        assert!(!a.ready);
        a.hook(&hook("UserPromptSubmit"), 6).unwrap();
        a.hook(
            &json!({"hook_event_name":"PreToolUse","tool_use_id":"tool"}),
            7,
        )
        .unwrap();
        a.hook(&stop, 8).unwrap();
        assert!(!a.ready);
        a.hook(
            &json!({"hook_event_name":"PostToolUse","tool_use_id":"tool"}),
            9,
        )
        .unwrap();
        a.hook(&stop, 10).unwrap();
        assert!(a.ready);
        let mut missing = stop.clone();
        missing.as_object_mut().unwrap().remove("background_tasks");
        a.hook(&missing, 11).unwrap();
        assert!(!a.ready);
        let mut background = stop.clone();
        background["session_crons"] = json!([{}]);
        a.hook(&background, 12).unwrap();
        assert!(!a.ready);
        a.bind("new-run");
        a.hook(&stop, 13).unwrap();
        assert!(!a.ready);
        a.hook(&hook("SessionStart"), 14).unwrap();
        for i in 0..257 {
            a.hook(
                &json!({"hook_event_name":"PreToolUse","tool_use_id":format!("tool-{i}")}),
                15,
            )
            .unwrap();
        }
        assert_eq!(a.tools.len(), 256);
        assert!(!a.instrumented);
        a.hook(&hook("SessionStart"), 16).unwrap();
        assert!(a.tools.is_empty() && a.subagents.is_empty());
    }
    #[test]
    fn native_child_stop_defers_to_waiting_screen_until_completion() {
        let mut a = Activity::default();
        a.bind("run");
        for (i, v) in [
            json!({"hook_event_name":"SessionStart"}),
            json!({"hook_event_name":"UserPromptSubmit"}),
            json!({"hook_event_name":"SubagentStart","agent_id":"child"}),
            json!({"hook_event_name":"Stop","stop_hook_active":false,"background_tasks":[{}],"session_crons":[]}),
        ].iter().enumerate() {
            a.hook(v, i as u64).unwrap();
        }
        assert!(!a.ready);
        assert!(
            a.foreground().is_none(),
            "parent Stop must not override a live child wait with idle"
        );
        a.hook(
            &json!({"hook_event_name":"SubagentStop","agent_id":"child"}),
            4,
        )
        .unwrap();
        assert!(a.foreground().is_none());
        a.hook(&json!({"hook_event_name":"UserPromptSubmit"}), 5)
            .unwrap();
        a.hook(&json!({"hook_event_name":"Stop","stop_hook_active":false,"background_tasks":[],"session_crons":[]}), 6).unwrap();
        assert_eq!(a.foreground().unwrap().transition.status(), "idle");
        assert!(a.ready);
    }
    #[test]
    fn background_subagent_turn_from_real_claude_payloads_ends_ready() {
        // Order seen from Claude Code 2.1.302 with a background subagent.
        let mut a = Activity::default();
        a.bind("run");
        let stop = |bg: Value| json!({"hook_event_name":"Stop","background_tasks":bg,"session_crons":[],"stop_hook_active":false});
        let sub =
            |event, id, kind| json!({"hook_event_name":event,"agent_id":id,"agent_type":kind});
        for (i, v) in [
            json!({"hook_event_name":"SessionStart"}),
            json!({"hook_event_name":"UserPromptSubmit"}),
            json!({"hook_event_name":"PreToolUse","tool_use_id":"t1"}),
            json!({"hook_event_name":"PostToolUse","tool_use_id":"t1"}),
            sub("SubagentStart", "a1", "general-purpose"),
            stop(json!([{}])),
            sub("SubagentStop", "a1", "general-purpose"),
            json!({"hook_event_name":"UserPromptSubmit"}),
            sub("SubagentStop", "internal", ""),
            stop(json!([])),
        ]
        .iter()
        .enumerate()
        {
            a.hook(v, i as u64).unwrap();
            assert_eq!(a.ready, i == 9, "event {i}");
        }
        a.hook(&sub("SubagentStop", "internal-2", ""), 10).unwrap();
        assert!(
            a.ready && a.instrumented,
            "an internal stop after Stop keeps readiness"
        );
        a.hook(&sub("SubagentStop", "unknown", "general-purpose"), 11)
            .unwrap();
        assert!(
            !a.ready && !a.instrumented,
            "an unmatched typed stop still fails closed"
        );
    }
    #[test]
    fn idle_window_requires_continuity_and_resets_for_activity_or_clock_changes() {
        let p = Policy::default();
        assert_eq!(p.idle_for_secs, 1800);
        assert!(!p.enabled);
        let mut w = Window::default();
        assert_eq!(w.update(json!(1), true, 100, &p), 0);
        for t in (160..=1900).step_by(60) {
            w.update(json!(1), true, t, &p);
        }
        assert_eq!(w.since, Some(100));
        assert_eq!(w.update(json!(1), true, 1900, &p), 1800);
        assert_eq!(w.update(json!(2), true, 1960, &p), 0);
        assert_eq!(w.update(json!(2), true, 2200, &p), 0);
        assert_eq!(w.update(json!(2), true, 2000, &p), 0);
        w.update(json!(2), false, 2060, &p);
        assert_eq!(w.since, None);
        let max = Policy {
            poll_interval_secs: u64::MAX,
            idle_for_secs: u64::MAX,
            ..p
        };
        w.update(json!(3), true, 0, &max);
        assert_eq!(w.update(json!(3), true, u64::MAX, &max), u64::MAX);
        let mut epoch = u64::MAX;
        assert!(increment(&mut epoch).is_err());
        assert_eq!(epoch, u64::MAX);
    }
    #[test]
    fn proposal_revalidation_catches_input_queue_protection_build_and_membership_changes() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let executable = d.path().join("claude");
        fs::write(&executable, "#!/bin/sh\n# old\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let tmux = d.path().join("tmux");
        let core = Core::new(d.path().join("s"), tmux.clone()).unwrap();
        let project = core.register_project("p", d.path()).unwrap();
        let a = core
            .register_agent(
                &project.id,
                "worker",
                d.path(),
                vec![executable.to_string_lossy().into()],
                "generic",
            )
            .unwrap();
        let mut r = core.registry().unwrap();
        r.agents[0].conversation = Some("conversation".into());
        let old = core.resolve_build(&r.agents[0]).unwrap().1;
        fs::write(&executable, "#!/bin/sh\n# replacement build\n").unwrap();
        struct IdleProcess(std::process::Child);
        impl Drop for IdleProcess {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        use std::os::unix::process::CommandExt;
        let mut command = crate::child_command("/bin/sleep");
        command.arg("120");
        // SAFETY: only the async-signal-safe setsid syscall runs between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let idle = IdleProcess(command.spawn().unwrap());
        let pid = idle.0.id().to_string();
        let run = crate::Run {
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
            started_at: now(),
            running_build: Some(old),
            context_at_start: None,
            context_now: None,
        };
        let row = format!(
            "$0\t@0\t%0\t{pid}\t0\t\trun\t{}\t{}\t0\t0",
            a.id, project.id
        );
        fs::write(&tmux,format!("#!/bin/sh\ncase \"$6\" in\nshow-options) if [ \"$7\" = -gq ]; then printf '@pctl_instance %s\\n%s\\n' '{}' '{}'; else echo '{}'; fi ;;\nlist-panes) printf '%s\\n' '{}' ;;\ncapture-pane) echo '> ' ;;\nlist-sessions) printf '$0\\t0\\n' ;;\nesac\n",r.server_instance,row,r.server_instance,row)).unwrap();
        fs::set_permissions(&tmux, fs::Permissions::from_mode(0o700)).unwrap();
        r.runs.push(run);
        core.save(&r).unwrap();
        let activity = Activity {
            run_id: "run".into(),
            conversation: Some("conversation".into()),
            instrumented: true,
            ready: true,
            ..Activity::default()
        };
        let cohort = json!([{"agent":a.id,"run":"run","activity":activity,"protected":false,"queue":{"pending":0,"unresolved":false,"files":[]},"attached":"0","status":"idle"}]);
        let mut state = State::default();
        state.sessions.insert(a.id.clone(), activity);
        state.projects.insert(
            project.id.clone(),
            Window {
                epoch: "project-epoch".into(),
                cohort: cohort.clone(),
                since: Some(now().saturating_sub(1800)),
                last_seen: now(),
            },
        );
        core.save_refresh_state(state, &r).unwrap();
        let mut proposal = json!({"server_instance":r.server_instance,"project_id":project.id,"agent_id":a.id,"run_id":"run","conversation":"conversation","project_epoch":"project-epoch",
            "input_epoch":0,"queue_epoch":0,"target_build":core.resolve_build(&r.agents[0]).unwrap().1,"active":false});
        let policy = Policy::default();
        assert!(
            core.refresh_proposal_valid_locked(&r, &proposal, &policy)
                .unwrap()
        );
        proposal["project_epoch"] = json!("old-project-epoch");
        assert!(
            !core
                .refresh_proposal_valid_locked(&r, &proposal, &policy)
                .unwrap()
        );
        proposal["project_epoch"] = json!("project-epoch");
        proposal["queue_epoch"] = json!(1);
        assert!(
            !core
                .refresh_proposal_valid_locked(&r, &proposal, &policy)
                .unwrap()
        );
        proposal["queue_epoch"] = json!(0);
        let target = proposal["target_build"].clone();
        proposal["target_build"] = Value::Null;
        assert!(
            !core
                .refresh_proposal_valid_locked(&r, &proposal, &policy)
                .unwrap()
        );
        proposal["target_build"] = target;
        let mut extra = r.agents[0].clone();
        extra.id = "extra".into();
        r.agents.push(extra);
        assert!(
            !core
                .refresh_proposal_valid_locked(&r, &proposal, &policy)
                .unwrap()
        );
        r.agents.pop();
        r.agents[0].protected = true;
        assert!(
            !core
                .refresh_proposal_valid_locked(&r, &proposal, &policy)
                .unwrap()
        );
        r.agents[0].protected = false;
        core.refresh_event_locked(&r, &a.id, "run", "input")
            .unwrap();
        assert!(
            !core
                .refresh_proposal_valid_locked(&r, &proposal, &policy)
                .unwrap()
        );
        // Removing an agent also removes its owned activity record, with no tombstones.
        r.agents.clear();
        r.runs.clear();
        core.save_refresh_state(core.refresh_state().unwrap(), &r)
            .unwrap();
        assert!(core.refresh_state().unwrap().sessions.is_empty());
    }
    #[test]
    fn synthetic_hook_status_preserves_refresh_safety_and_requires_fresh_instrumentation() {
        let mut a = Activity::default();
        a.bind("run");
        let fixture: Value =
            serde_json::from_str(include_str!("../tests/fixtures/hook-status/events.json"))
                .unwrap();
        assert_eq!(fixture["synthetic"], true);
        let event = |name: &str| &fixture["events"][name];
        a.hook(event("submit"), 1).unwrap();
        assert!(a.foreground().is_none());
        a.hook(event("start"), 2).unwrap();
        assert!(a.foreground().is_none());
        a.hook(event("submit"), 3).unwrap();
        assert_eq!(a.foreground().unwrap().transition.status(), "working");
        a.hook(event("stop"), 4).unwrap();
        assert_eq!(a.foreground().unwrap().transition.status(), "idle");
        assert!(a.ready);
        a.hook(event("child_stop"), 5).unwrap();
        a.hook(event("idle_notice"), 6).unwrap();
        assert_eq!(a.foreground().unwrap().transition.status(), "idle");
        a.hook(event("permission"), 7).unwrap();
        assert_eq!(a.foreground().unwrap().transition.status(), "blocked");
        a.event("input", 8).unwrap();
        assert!(a.foreground().is_none());
        a.hook(event("submit"), 9).unwrap();
        a.hook(event("continued_stop"), 10).unwrap();
        assert!(a.foreground().is_none());
        assert!(!a.ready);
        a.hook(event("submit"), 11).unwrap();
        a.hook(
            &json!({"hook_event_name":"Stop","stop_hook_active":false}),
            12,
        )
        .unwrap();
        assert_eq!(a.foreground().unwrap().transition.status(), "idle");
        assert!(!a.ready);
        a.hook(event("failure"), 13).unwrap();
        assert!(a.foreground().is_none());
        a.hook(event("submit"), 14).unwrap();
        a.hook(event("unknown"), 15).unwrap();
        assert!(a.foreground().is_none());
        a.bind("new");
        assert!(a.foreground().is_none());
    }
    #[test]
    fn disagreement_diagnostics_never_wait_on_a_lock_held_by_the_status_reader() {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "missing-tmux".into()).unwrap();
        let expected = Foreground {
            transition: Transition::Stop,
            revision: 1,
            input_epoch: 0,
            disagreements: BTreeSet::new(),
        };
        let _lock = core.lock().unwrap();
        let start = std::time::Instant::now();
        core.observe_foreground("run", &expected, StatusObservation::Screen("working"))
            .unwrap();
        core.observe_foreground("run", &expected, StatusObservation::RawClient)
            .unwrap();
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }
    #[test]
    fn future_foreground_evidence_falls_back_without_losing_typing_provenance() {
        let mut a = Activity::default();
        a.bind("run");
        let mut value = serde_json::to_value(&a).unwrap();
        value["instrumented"] = json!(true);
        value["last_person_input"] = json!(std::time::Duration::from_secs(3));
        value["foreground"] = json!({"transition":"FutureEvent","revision":1,"input_epoch":0});
        let parsed: Activity = serde_json::from_value(value).unwrap();
        assert!(parsed.foreground().is_none());
        assert_eq!(
            parsed.last_person_input,
            Some(std::time::Duration::from_secs(3))
        );
    }
    #[test]
    fn wake_hint_is_private_atomic_and_changes_signature_even_with_a_coarse_clock() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "missing-tmux".into()).unwrap();
        core.status_changed().unwrap();
        let path = core.state.join("hook-status.json");
        let first = crate::bridge::inputs_signature(&core);
        let stamp = fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap()["revision"]
                .is_string()
        );
        core.status_changed().unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        assert_ne!(crate::bridge::inputs_signature(&core), first);
        fs::rename(&path, core.state.join("old-hint")).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(core.status_changed().is_err());
        assert!(
            !fs::read_dir(&core.state)
                .unwrap()
                .any(|p| crate::atomic::is_old_temp(&p.unwrap().file_name().to_string_lossy()))
        );
    }
    #[test]
    fn queued_messages_preserve_native_blocking_but_still_revoke_refresh_readiness() {
        let mut a = Activity::default();
        a.bind("run");
        let hook = |event| json!({"hook_event_name":event});
        a.hook(&hook("SessionStart"), 1).unwrap();
        a.hook(&hook("UserPromptSubmit"), 2).unwrap();
        let epoch = a.status_epoch();
        a.event("queue", 3).unwrap();
        assert_eq!(a.status_epoch(), epoch);
        assert_eq!(a.foreground().unwrap().transition.status(), "working");
        a.hook(
            &json!({"hook_event_name":"Notification","notification_type":"permission_prompt"}),
            4,
        )
        .unwrap();
        a.event("queue", 5).unwrap();
        assert_eq!(a.foreground().unwrap().transition.status(), "blocked");
        a.hook(&json!({"hook_event_name":"Stop","stop_hook_active":false,"background_tasks":[],"session_crons":[]}),6).unwrap();
        assert_eq!(a.foreground().unwrap().transition.status(), "idle");
        assert!(!a.ready);
        a.event("input", 7).unwrap();
        assert!(a.foreground().is_none());
    }
    #[test]
    fn foreground_epoch_projection_handles_the_full_counter_range() {
        let mut a = Activity {
            input_epoch: u64::MAX - 1,
            queue_epoch: u64::MAX - 2,
            ..Activity::default()
        };
        assert_eq!(a.status_epoch(), Some(1));
        a.event("queue", 1).unwrap();
        assert_eq!(a.status_epoch(), Some(1));
        assert!(a.event("input", 2).is_err());
        a.input_epoch = 0;
        a.queue_epoch = 0;
        assert_eq!(a.status_epoch(), Some(0));
        a.input_epoch = u64::MAX;
        assert_eq!(a.status_epoch(), Some(u64::MAX));
        a.input_epoch = 0;
        a.queue_epoch = 1;
        assert!(a.status_epoch().is_none());
    }
}
