//! Launch-time executable identity; this never runs a harness to ask its version.
use crate::{Agent, Core, Run};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Build {
    pub resolved_path: PathBuf,
    pub size: u64,
    pub mtime_seconds: i64,
    pub mtime_nanoseconds: i64,
    pub inode: u64,
    pub device: u64,
    #[serde(default)]
    pub interpreter: Option<Box<Build>>,
    #[serde(default, flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}
impl Build {
    // Opaque extensions must survive writes without establishing an executable change.
    fn same_fingerprint(&self, other: &Self) -> bool {
        self.resolved_path == other.resolved_path
            && self.size == other.size
            && self.mtime_seconds == other.mtime_seconds
            && self.mtime_nanoseconds == other.mtime_nanoseconds
            && self.inode == other.inode
            && self.device == other.device
            && match (&self.interpreter, &other.interpreter) {
                (Some(a), Some(b)) => a.same_fingerprint(b),
                (None, None) => true,
                _ => false,
            }
    }
    fn read(path: &Path) -> Result<Self> {
        let resolved_path = fs::canonicalize(path)?;
        resolved_path
            .to_str()
            .context("executable path is not UTF-8")?;
        let m = fs::metadata(&resolved_path)?;
        ensure!(m.is_file() && m.mode() & 0o111 != 0, "not executable");
        Ok(Self {
            extra: Default::default(),
            resolved_path,
            size: m.len(),
            mtime_seconds: m.mtime(),
            mtime_nanoseconds: m.mtime_nsec(),
            inode: m.ino(),
            device: m.dev(),
            interpreter: None,
        })
    }
}

/// Capture once at process entry; later on-disk replacements are not this running image.
#[doc(hidden)]
pub fn own_executable() -> Option<&'static Build> {
    static OWN: std::sync::OnceLock<Option<Build>> = std::sync::OnceLock::new();
    OWN.get_or_init(|| {
        std::env::current_exe()
            .ok()
            .and_then(|p| Build::read(&p).ok())
    })
    .as_ref()
}
pub(crate) fn own_executable_available() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|p| Build::read(&p).ok())
        .zip(own_executable())
        .is_some_and(|(available, own)| own.same_fingerprint(&available))
}
pub(crate) fn same_executable(expected: &str) -> bool {
    serde_json::from_str::<Build>(expected)
        .is_ok_and(|expected| own_executable().is_some_and(|own| own.same_fingerprint(&expected)))
}

// Only the env assignment form used by PCTL's model wrapper is unambiguous here.
fn command_index(argv: &[String]) -> Option<usize> {
    let first = argv.first()?;
    if Path::new(first).file_name()?.to_str()? != "env" {
        return Some(0);
    }
    argv.iter()
        .enumerate()
        .skip(1)
        .find_map(|(i, s)| {
            if s.starts_with('-') {
                Some(None)
            } else if s.contains('=') {
                None
            } else {
                Some(Some(i))
            }
        })
        .flatten()
}
impl Core {
    pub(crate) fn resolve_build(&self, a: &Agent) -> Option<(usize, Build)> {
        self.resolve_build_in(a, &mut HashMap::new(), false)
    }
    /// `listed`: for a list, which may take the launcher PATH kept from a recent one.
    fn resolve_build_in(
        &self,
        a: &Agent,
        paths: &mut HashMap<String, Option<String>>,
        listed: bool,
    ) -> Option<(usize, Build)> {
        let i = command_index(&a.argv)?;
        let cwd = Path::new(&a.cwd);
        let mut search_path: Option<Option<String>> = None;
        let mut resolve = |command: &str| -> Option<Build> {
            if command.contains('/') {
                let p = Path::new(command);
                return Build::read(&if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    cwd.join(p)
                })
                .ok();
            }
            let path = search_path
                .get_or_insert_with(|| {
                    let mut path = paths
                        .entry(a.project_id.clone())
                        .or_insert_with(|| {
                            if listed {
                                self.launcher_path(a)
                            } else {
                                self.launcher_path_now(a)
                            }
                        })
                        .clone();
                    for setting in &a.argv[..i] {
                        if let Some(value) = setting.strip_prefix("PATH=") {
                            path = Some(value.into());
                        }
                    }
                    path
                })
                .as_ref()?;
            std::env::split_paths(path).find_map(|p| {
                let p = if p.is_absolute() { p } else { cwd.join(p) };
                Build::read(&p.join(command)).ok()
            })
        };
        let mut build = resolve(&a.argv[i])?;
        // Record a script's entrypoint as well as its interpreter, never just the latter.
        let mut f = std::fs::File::open(&build.resolved_path).ok()?;
        let mut header = [0; 256];
        let n = std::io::Read::read(&mut f, &mut header).ok()?;
        if header[..n].starts_with(b"#!") {
            let line = std::str::from_utf8(header[..n].split(|b| *b == b'\n').next()?).ok()?;
            let words: Vec<_> = line[2..].split_whitespace().collect();
            let first = *words.first()?;
            let interpreter = if Path::new(first).file_name()?.to_str()? == "env" {
                if words.len() != 2 || words[1].starts_with('-') {
                    return None;
                }
                words[1]
            } else {
                first
            };
            build.interpreter = Some(Box::new(resolve(interpreter)?));
        }
        Some((i, build))
    }
    /// The PATH a session of the project is started with, as a list reads it: the long-lived app
    /// and bridge list often (two tmux processes per project), so the answer is kept for a while.
    // shortcut: a PATH changed in tmux shows in `stale` up to 30 s late; drop the cache if a
    // launcher ever needs it sooner.
    fn launcher_path(&self, a: &Agent) -> Option<String> {
        type Kept = BTreeMap<(PathBuf, String), (Instant, Option<String>)>;
        static KEPT: Mutex<Kept> = Mutex::new(BTreeMap::new());
        let key = (self.state.clone(), a.project_id.clone());
        let kept = KEPT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned();
        if let Some((_, path)) = kept.filter(|(at, _)| at.elapsed() < Duration::from_secs(30)) {
            return path;
        }
        let path = self.launcher_path_now(a);
        let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
        kept.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(30));
        kept.insert(key, (Instant::now(), path.clone()));
        path
    }
    fn launcher_path_now(&self, a: &Agent) -> Option<String> {
        let r = self.registry().ok()?;
        let session = r
            .runs
            .iter()
            .find(|r| r.project_id == a.project_id)
            .map(|r| r.session.clone())
            .or_else(|| self.project_session(&r, &a.project_id).ok().flatten());
        self.backend().launcher_path(session.as_deref())
    }
    pub(crate) fn build_fields(
        &self,
        a: &Agent,
        run: Option<&Run>,
        status: &str,
        paths: &mut HashMap<String, Option<String>>,
    ) -> Value {
        let installed = self.resolve_build_in(a, paths, true).map(|(_, b)| b);
        let running = run.and_then(|r| r.running_build.as_ref());
        let stale = matches!(status, "idle" | "working" | "blocked")
            .then(|| {
                running
                    .zip(installed.as_ref())
                    .map(|(a, b)| !a.same_fingerprint(b))
            })
            .flatten();
        let mut blockers = Vec::new();
        if status != "idle" {
            blockers.push(format!("status:{status}"));
        }
        if a.protected {
            blockers.push("protected".into());
        }
        if a.conversation.is_none() {
            blockers.push("conversation_unknown".into());
        }
        let harness = crate::session::harness(&a.argv);
        // A profile that picks its own conversation is restarted by it, not by the saved ID.
        // (Codex's `-c` sets a config value.)
        let picks: &[&str] = match harness {
            "codex" => &["resume", "fork"],
            "opencode" => &["-c", "--continue", "-s", "--session"],
            _ => &["--resume", "-r", "--continue", "-c", "--session-id"],
        };
        if crate::session::harness_args(&a.argv).iter().any(|s| {
            picks.contains(&s.as_str())
                || s.starts_with("--resume=")
                || s.starts_with("--session-id=")
                || s.starts_with("--session=")
        }) {
            blockers.push("conversation_selector_unverified".into());
        }
        // The harnesses whose restart resumes the saved conversation (session::launch_argv).
        if !["claude", "codex", "opencode"].contains(&harness) {
            blockers.push("harness_not_verified".into());
        }
        match stale {
            None => {
                if running.is_none() {
                    blockers.push("launch_build_missing".into());
                }
                if installed.is_none() {
                    blockers.push("installed_build_unresolved".into());
                }
            }
            Some(false) => blockers.push("already_current".into()),
            _ => {}
        }
        let mut visible = json!(false);
        if let Some(run) = run {
            if matches!(status, "idle" | "working" | "starting" | "blocked") {
                blockers.extend(crate::foreground::work_blockers(&run.pid));
            }
            match self.app_viewed(&run.id) {
                Ok((viewed, legacy)) => {
                    visible = json!(viewed);
                    if legacy {
                        blockers.push("app_visible".into());
                    }
                }
                Err(_) => {
                    visible = Value::Null;
                    blockers.push("app_visibility_unknown".into());
                }
            }
        }
        json!({"running_build": running, "installed_build": installed,
            "stale": stale.map_or(json!("unknown"), |s| json!(s)),
            "protected": a.protected, "app_visible": visible, "swap_blockers": blockers})
    }
    /// This process's viewer record; `viewer` names one of several in one process (a web page).
    fn viewer_path(&self, viewer: &str) -> std::path::PathBuf {
        let pid = std::process::id();
        self.state.join("viewers").join(if viewer.is_empty() {
            format!("{pid}.json")
        } else {
            format!("{pid}-{viewer}.json")
        })
    }
    pub(crate) fn set_app_viewed(
        &self,
        runs: &[String],
        viewer: &str,
        input_recorded_first: bool,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let r = self.registry()?;
        let dir = self.state.join("viewers");
        let pid = std::process::id().to_string();
        let old: serde_json::Value = fs::read(self.viewer_path(viewer))
            .ok()
            .and_then(|s| serde_json::from_slice(&s).ok())
            .unwrap_or(serde_json::Value::Null);
        let old_runs: Vec<String> = old["runs"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let old_legacy = if old["input_recorded_first"] == true {
            &[][..]
        } else {
            old_runs.as_slice()
        };
        let legacy = if input_recorded_first { &[][..] } else { runs };
        if old_legacy != legacy {
            for run in &r.runs {
                if old_legacy.contains(&run.id) || legacy.contains(&run.id) {
                    self.refresh_event_locked(&r, &run.agent_id, &run.id, "visibility")?;
                }
            }
        }
        // A record that says its app is the one in use, or where the person is, stays (with no
        // runs) until the app leaves; keys someone else writes into it stay.
        if runs.is_empty() && old["device"].is_null() && old.get("cell").is_none() {
            let path = self.viewer_path(viewer);
            if path.exists() {
                fs::remove_file(path)?;
            }
            return Ok(());
        }
        fs::create_dir_all(&dir)?;
        let mut record = old.as_object().cloned().unwrap_or_default();
        record.insert("pid".into(), json!(pid));
        record.insert("start".into(), json!(crate::process_start(&pid)?));
        record.insert("runs".into(), json!(runs));
        record.insert("input_recorded_first".into(), json!(input_recorded_first));
        crate::atomic_json(
            &self.viewer_path(viewer),
            &serde_json::Value::Object(record),
        )
    }
    /// An app (or its bridge) ends: it views nothing, and its record goes.
    pub(crate) fn leave_app(&self, viewer: &str) -> Result<()> {
        self.set_app_viewed(&[], viewer, true)?;
        let path = self.viewer_path(viewer);
        if path.exists() {
            fs::remove_file(path)?;
        }
        Ok(())
    }
    /// The app the person is using on this computer: the `device` of the live viewer record with
    /// the newest accepted claim. None while none says so. Only explicit web takes can own sizing.
    pub(crate) fn app_active(&self) -> Option<String> {
        self.active_claim().map(|(_, device)| device)
    }
    fn active_claim(&self) -> Option<(u64, String)> {
        let mut seen: Vec<(u64, String, String, String, std::path::PathBuf)> = vec![];
        for (path, v) in viewer_records(&self.state.join("viewers")) {
            if let (Some(at), Some(device), Some(pid), Some(start)) = (
                active_order(&v),
                v["device"].as_str(),
                v["pid"].as_str(),
                v["start"].as_str(),
            ) && (!device.starts_with("web-") || v["size_take"] == true)
            {
                seen.push((at, device.into(), pid.into(), start.into(), path));
            }
        }
        // The newest that still runs (a record outlives a killed app).
        seen.sort_by_key(|a| std::cmp::Reverse(a.0));
        seen.into_iter()
            .find(|(_, _, pid, start, path)| viewer_runs(path, pid, start))
            .map(|(seq, device, ..)| (seq, device))
    }
    /// This process's viewer record says its app (`device`) is the one in use, as of now.
    /// `graphics`: whether that app draws pictures (kitty); None keeps it. `take`: explicit sizing intent.
    pub(crate) fn set_app_active(
        &self,
        device: &str,
        graphics: Option<bool>,
        viewer: &str,
        take: bool,
    ) -> Result<()> {
        self.set_app_active_at(device, graphics, viewer, take, now_ms())
    }
    fn set_app_active_at(
        &self,
        device: &str,
        graphics: Option<bool>,
        viewer: &str,
        take: bool,
        at: u64,
    ) -> Result<()> {
        ensure!(
            !device.is_empty()
                && device.len() <= 64
                && device
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-'),
            "device is not an app id"
        );
        if device.starts_with("web-") && !take {
            return Ok(());
        }
        // The record is also written with the focus and the viewed runs, under this lock: a write
        // without it can put back an older focus.
        let _lock = self.lock()?;
        let seq = self
            .active_claim()
            .map_or(0, |(seq, _)| seq)
            .checked_add(1)
            .context("active claim sequence exhausted")?;
        let pid = std::process::id().to_string();
        let path = self.viewer_path(viewer);
        let old: Value = fs::read(&path)
            .ok()
            .and_then(|s| serde_json::from_slice(&s).ok())
            .unwrap_or(Value::Null);
        fs::create_dir_all(path.parent().context("missing parent")?)?;
        let mut record = old.as_object().cloned().unwrap_or_default();
        record.insert("pid".into(), json!(pid));
        // Cached: a claim comes with every half second of typing, and `ps` is a process start.
        let start = crate::process_start_cached(&pid).context("this app's start time")?;
        record.insert("start".into(), json!(start));
        record.entry("runs").or_insert_with(|| json!([]));
        record.insert("device".into(), json!(device));
        if let Some(g) = graphics {
            record.insert("graphics".into(), json!(g));
        }
        record.insert("size_take".into(), json!(take));
        record.insert("active_seq".into(), json!(seq));
        record.insert("active_at".into(), json!(at));
        crate::atomic_json(&path, &Value::Object(record))
    }
    /// Say where this app's person is: `{app, project, tab, cell}` (ids of the shared layout), or
    /// nothing (the app leaves). Agents' placement leaves every live app's cell alone. The record
    /// is the same file as the viewed runs (`viewers/<pid>.json`) and goes with its process.
    pub fn set_app_focus(&self, focus: Option<&serde_json::Value>, viewer: &str) -> Result<()> {
        let _lock = self.lock()?;
        let dir = self.state.join("viewers");
        let pid = std::process::id().to_string();
        let path = self.viewer_path(viewer);
        let old: serde_json::Value = fs::read(&path)
            .ok()
            .and_then(|s| serde_json::from_slice(&s).ok())
            .unwrap_or(serde_json::Value::Null);
        let mut record = old.as_object().cloned().unwrap_or_default();
        for k in ["app", "project", "tab", "cell"] {
            record.remove(k);
        }
        match focus {
            Some(f) => {
                for k in ["app", "project", "tab", "cell"] {
                    ensure!(
                        f[k].as_str().is_some_and(|v| v.len() <= 200),
                        "focus needs {k}"
                    );
                    record.insert(k.into(), f[k].clone());
                }
            }
            None if record
                .get("runs")
                .and_then(|r| r.as_array())
                .is_none_or(|r| r.is_empty()) =>
            {
                if path.exists() {
                    fs::remove_file(path)?;
                }
                return Ok(());
            }
            None => {}
        }
        fs::create_dir_all(&dir)?;
        record.insert("pid".into(), json!(pid));
        record.insert("start".into(), json!(crate::process_start(&pid)?));
        record.entry("runs").or_insert_with(|| json!([]));
        crate::atomic_json(&path, &serde_json::Value::Object(record))
    }
    /// The apps that run and look at this computer, as their records say: the device id and whether it
    /// draws pictures (None: an older app that did not say).
    pub fn app_viewers(&self) -> Vec<(String, Option<bool>)> {
        let mut seen: Vec<(u64, String, Option<bool>)> = vec![];
        for (path, v) in viewer_records(&self.state.join("viewers")) {
            if let (Some(device), Some(pid), Some(start)) =
                (v["device"].as_str(), v["pid"].as_str(), v["start"].as_str())
                && viewer_runs(&path, pid, start)
            {
                seen.push((
                    active_order(&v).unwrap_or(0),
                    device.into(),
                    v["graphics"].as_bool(),
                ));
            }
        }
        seen.sort_by_key(|a| std::cmp::Reverse(a.0));
        seen.dedup_by(|a, b| a.1 == b.1);
        seen.into_iter().map(|(_, d, g)| (d, g)).collect()
    }
    /// Where the people of the running apps are: one `{app, project, tab, cell}` per live record.
    pub fn app_foci(&self) -> Vec<serde_json::Value> {
        viewer_records(&self.state.join("viewers"))
            .into_iter()
            .filter_map(|(_, v)| {
            let (pid, start) = (v["pid"].as_str()?, v["start"].as_str()?);
            (crate::process_start_cached(pid).as_deref() == Some(start) && v["cell"].is_string())
                .then(|| json!({"app": v["app"], "device": v["device"], "project": v["project"], "tab": v["tab"], "cell": v["cell"]}))
        })
        .collect()
    }
    fn app_viewed(&self, run: &str) -> Result<(bool, bool)> {
        let (mut visible, mut legacy) = (false, false);
        for (path, v) in viewer_records(&self.state.join("viewers")) {
            let pid = v["pid"].as_str().context("missing viewer pid")?;
            let start = v["start"].as_str().context("missing viewer generation")?;
            if viewer_runs(&path, pid, start)
                && v["runs"]
                    .as_array()
                    .context("missing viewer runs")?
                    .iter()
                    .any(|r| r == run)
            {
                visible = true;
                legacy |= v["input_recorded_first"] != true;
            }
        }
        Ok((visible, legacy))
    }
}

/// The viewer records (`viewers/<pid>.json`) with their paths. A file still being written (the
/// temporary of `atomic_json`, which is not `.json` and may already hold a whole record) or one that
/// does not read or parse is no record: counting it showed one app twice, and its removal under the
/// writer failed the write.
fn viewer_records(dir: &std::path::Path) -> Vec<(std::path::PathBuf, Value)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return vec![];
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| {
            let v = serde_json::from_slice(&fs::read(&p).ok()?).ok()?;
            Some((p, v))
        })
        .collect()
}

/// Whether the app of the viewer record at `path` still runs. Every list asks this of every record
/// for every session, so the answer is cached per process, and a record whose app is verifiably
/// gone (no such PID, or another process holds it now) is removed. A PID that exists but whose
/// start could not be read keeps its record.
fn viewer_runs(path: &std::path::Path, pid: &str, start: &str) -> bool {
    let now = crate::process_start_cached(pid);
    let gone = match &now {
        Some(now) => now != start,
        None => pid.parse::<u32>().is_ok_and(|p| p > 0) && !crate::pid_alive(pid),
    };
    if gone {
        let _ = fs::remove_file(path);
    }
    !gone && now.as_deref() == Some(start)
}

fn active_order(v: &Value) -> Option<u64> {
    // Older apps have only a timestamp; new claims advance beyond the current live owner.
    v["active_seq"].as_u64().or_else(|| v["active_at"].as_u64())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unknown_build_metadata_does_not_make_an_unchanged_executable_stale() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path().join("state"), "/missing-tmux".into()).unwrap();
        let project = core.register_project("p", dir.path()).unwrap();
        let agent = core
            .register_agent(
                &project.id,
                "a",
                dir.path(),
                vec!["/bin/sh".into()],
                "generic",
            )
            .unwrap();
        let mut build = core.resolve_build(&agent).unwrap().1;
        build.extra.insert("future_digest".into(), json!("opaque"));
        let run: Run = serde_json::from_value(json!({"id":"run", "agent_id":agent.id,
            "project_id":project.id, "server_instance":"server", "session":"$1", "pane":"%1",
            "window":"@1", "pid":"1", "process_start":"birth", "started_at":1, "running_build":build})).unwrap();
        let mut plain = build.clone();
        plain.extra.clear();
        plain.interpreter = Some(Box::new(plain.clone()));
        let mut extended = plain.clone();
        extended
            .interpreter
            .as_mut()
            .unwrap()
            .extra
            .insert("future_digest".into(), json!("opaque"));
        assert_ne!(plain, extended); // Whole-registry consistency still sees extension changes.
        assert!(plain.same_fingerprint(&extended));
        extended.interpreter.as_mut().unwrap().inode ^= 1;
        assert!(!plain.same_fingerprint(&extended));
        let fields = core.build_fields(&agent, Some(&run), "idle", &mut HashMap::new());
        assert_eq!(fields["stale"], false);
        assert!(
            fields["swap_blockers"]
                .as_array()
                .unwrap()
                .contains(&json!("already_current"))
        );
    }
    #[test]
    fn only_unambiguous_env_wrappers_resolve() {
        let index =
            |args: &[&str]| command_index(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(index(&["claude"]), Some(0));
        assert_eq!(index(&["env", "PATH=/test", "claude"]), Some(2));
        assert_eq!(index(&["/usr/bin/env", "A=b", "claude"]), Some(2));
        assert_eq!(index(&["env", "-S", "claude"]), None);
        assert_eq!(index(&["env", "A=b"]), None);
        assert_eq!(index(&[]), None);
    }
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn unrepresentable_paths_are_unknown_instead_of_json_errors() {
        use std::os::unix::{ffi::OsStringExt, fs::PermissionsExt};
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join(std::ffi::OsString::from_vec(vec![0xff]));
        fs::write(&file, b"fixture").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(Build::read(&file).is_err());
    }
    #[test]
    fn a_record_still_being_written_is_not_a_second_app() {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "tmux".into()).unwrap();
        let focus = json!({"app": "aaaa-1", "project": "p", "tab": "t", "cell": "c1"});
        core.set_app_focus(Some(&focus), "").unwrap();
        core.set_app_active("aaaa-1", None, "", false).unwrap();
        // What atomic_json leaves for a moment: the whole record under a temporary name.
        let dir = core.state.join("viewers");
        let rec = dir.join(format!("{}.json", std::process::id()));
        fs::copy(&rec, rec.with_extension("0123.tmp")).unwrap();
        assert_eq!(core.app_foci().len(), 1);
        assert_eq!(core.app_active().as_deref(), Some("aaaa-1"));
    }
    #[test]
    fn two_web_pages_of_one_process_are_two_places_and_each_leaves_alone() {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "tmux".into()).unwrap();
        let focus =
            |app: &str, cell: &str| json!({"app": app, "project": "p", "tab": "t", "cell": cell});
        core.set_app_focus(Some(&focus("web-a-w1", "c1")), "w1")
            .unwrap();
        core.set_app_focus(Some(&focus("web-a-w2", "c2")), "w2")
            .unwrap();
        let mut cells: Vec<_> = core.app_foci().iter().map(|f| f["cell"].clone()).collect();
        cells.sort_by_key(|c| c.to_string());
        assert_eq!(cells, [json!("c1"), json!("c2")]);
        core.leave_app("w1").unwrap();
        let left: Vec<_> = core.app_foci().iter().map(|f| f["cell"].clone()).collect();
        assert_eq!(left, [json!("c2")]);
    }
    #[test]
    fn claiming_the_app_never_puts_back_an_older_focus() {
        let d = tempfile::tempdir().unwrap();
        let core = std::sync::Arc::new(Core::new(d.path().join("s"), "tmux".into()).unwrap());
        let claimer = {
            let core = core.clone();
            std::thread::spawn(move || {
                for _ in 0..100 {
                    core.set_app_active("aaaa-1", None, "", false).unwrap();
                }
            })
        };
        let focus =
            |n: u32| json!({"app": "aaaa-1", "project": "p", "tab": "t", "cell": format!("c{n}")});
        for n in 0..100 {
            core.set_app_focus(Some(&focus(n)), "").unwrap();
            let seen = core.app_foci();
            assert_eq!(seen.len(), 1);
            assert_eq!(
                seen[0]["cell"],
                format!("c{n}"),
                "the focus just set is what is read"
            );
        }
        claimer.join().unwrap();
    }
    #[test]
    fn size_claims_in_the_same_millisecond_are_ordered() {
        let d = tempfile::tempdir().unwrap();
        let state = d.path().join("s");
        let native = Core::new(state.clone(), "tmux".into()).unwrap();
        let web = Core::new(state, "tmux".into()).unwrap();
        let read = |core: &Core, viewer| -> Value {
            serde_json::from_slice(&fs::read(core.viewer_path(viewer)).unwrap()).unwrap()
        };
        native
            .set_app_active_at("native-app", None, "", false, 123)
            .unwrap();
        let first = read(&native, "");
        web.set_app_active_at("web-device-w1", None, "w1", true, 123)
            .unwrap();
        let second = read(&web, "w1");
        assert_eq!(first["active_at"], second["active_at"]);
        assert!(
            second["active_seq"].as_u64().unwrap_or(0) > first["active_seq"].as_u64().unwrap_or(0),
            "the second claim must advance even when the clock does not"
        );
        assert_eq!(native.app_active().as_deref(), Some("web-device-w1"));
        native
            .set_app_active_at("native-app", None, "", false, 123)
            .unwrap();
        assert_eq!(read(&native, "")["active_at"], second["active_at"]);
        assert!(
            read(&native, "")["active_seq"].as_u64().unwrap_or(0)
                > second["active_seq"].as_u64().unwrap_or(0)
        );
        assert_eq!(web.app_active().as_deref(), Some("native-app"));
    }
    #[test]
    fn only_an_explicit_web_take_can_replace_the_native_size_owner() {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "tmux".into()).unwrap();
        core.set_app_active("web-device-w1", None, "w1", false)
            .unwrap();
        assert_eq!(
            core.app_active(),
            None,
            "a web page cannot own sizing alone"
        );
        core.set_app_active("native-app", None, "", false).unwrap();
        core.set_app_active("web-device-w2", None, "w2", false)
            .unwrap();
        assert_eq!(core.app_active().as_deref(), Some("native-app"));
        // A live record left by an older page has no explicit take marker.
        core.set_app_active("web-old-page", None, "w0", true)
            .unwrap();
        let path = core.viewer_path("w0");
        let mut legacy: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        legacy.as_object_mut().unwrap().remove("size_take");
        legacy["active_at"] = json!(u64::MAX);
        crate::atomic_json(&path, &legacy).unwrap();
        assert_eq!(core.app_active().as_deref(), Some("native-app"));
        core.set_app_active("web-device-w2", None, "w2", true)
            .unwrap();
        assert_eq!(core.app_active().as_deref(), Some("web-device-w2"));
        core.set_app_active("web-device-w2", None, "w2", false)
            .unwrap();
        assert_eq!(
            core.app_active().as_deref(),
            Some("web-device-w2"),
            "ordinary activity cannot replace an explicit take"
        );
        core.set_app_active("next-native-app", None, "", false)
            .unwrap();
        assert_eq!(core.app_active().as_deref(), Some("next-native-app"));
    }
    #[test]
    fn the_active_app_is_one_record_per_computer() {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "tmux".into()).unwrap();
        assert_eq!(core.app_active(), None);
        core.set_app_active("aaaa-1", None, "", false).unwrap();
        assert_eq!(core.app_active().as_deref(), Some("aaaa-1"));
        core.set_app_active("bbbb-2", None, "", false).unwrap();
        assert_eq!(
            core.app_active().as_deref(),
            Some("bbbb-2"),
            "the last one wins"
        );
        for bad in ["", "a b", "../x", "x\n", &"a".repeat(65)] {
            assert!(
                core.set_app_active(bad, None, "", false).is_err(),
                "{bad:?}"
            );
        }
        assert_eq!(core.app_active().as_deref(), Some("bbbb-2"));
        // The viewing list keeps the record's device and time, and is not what makes an app active.
        core.set_app_viewed(&["run".into()], "", true).unwrap();
        assert_eq!(core.app_active().as_deref(), Some("bbbb-2"));
        // Another live app (the parent process) with a later time wins; a dead one never does.
        let dir = core.state.join("viewers");
        let parent = std::os::unix::process::parent_id().to_string();
        let record = |pid: &str, start: String, device: &str, at: u64| {
            crate::atomic_json(
                &dir.join(format!("{pid}.json")),
                &json!({"pid": pid, "start": start, "runs": [], "device": device, "active_at": at}),
            )
            .unwrap();
        };
        record("999999", "gone".into(), "dead-3", u64::MAX);
        assert_eq!(
            core.app_active().as_deref(),
            Some("bbbb-2"),
            "dead: ignored"
        );
        record(
            &parent,
            crate::process_start(&parent).unwrap(),
            "cccc-4",
            u64::MAX - 1,
        );
        assert_eq!(core.app_active().as_deref(), Some("cccc-4"));
        core.set_app_viewed(&[], "", true).unwrap();
        assert_eq!(
            core.app_active().as_deref(),
            Some("cccc-4"),
            "leaving drops our record"
        );
    }
    #[test]
    fn records_of_apps_that_are_gone_are_removed_when_read_and_live_ones_kept() {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "tmux".into()).unwrap();
        let dir = core.state.join("viewers");
        fs::create_dir_all(&dir).unwrap();
        let record = |name: &str, pid: &str, start: &str| {
            let path = dir.join(format!("{name}.json"));
            crate::atomic_json(
                &path,
                &json!({"pid": pid, "start": start, "runs": ["run"], "device": name, "active_at": 1}),
            )
            .unwrap();
            path
        };
        let parent = std::os::unix::process::parent_id().to_string();
        let parent_start = crate::process_start(&parent).unwrap();
        // A process that has ended: its PID is free (asked right after it was reaped).
        let mut child = crate::child_command("/bin/sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .unwrap();
        let ended = child.id().to_string();
        child.wait().unwrap();
        let live = record("live", &parent, &parent_start);
        let reused = record("reused", &parent, "Thu Jan  1 00:00:00 1970");
        let gone = record("gone", &ended, "Thu Jan  1 00:00:00 1970");
        let odd = record("odd", "not-a-pid", "x");
        // A run no record shows: every record is looked at.
        assert!(!core.app_viewed("other").unwrap().0);
        assert!(live.exists(), "a live app keeps its record");
        assert!(!reused.exists(), "its PID now belongs to another process");
        assert!(!gone.exists(), "no such process");
        assert!(odd.exists(), "nothing proves it gone");
        assert!(
            core.app_viewed("run").unwrap().0,
            "the live record still counts"
        );
        fs::remove_file(&live).unwrap();
        let gone = record("gone", &ended, "Thu Jan  1 00:00:00 1970");
        assert_eq!(core.app_active(), None);
        assert!(!gone.exists(), "app_active removes it too");
    }
    #[test]
    fn only_legacy_viewers_block_refresh_and_all_viewers_clear_on_leave() {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().join("s"), "tmux".into()).unwrap();
        assert!(!core.app_viewed("run").unwrap().0);
        core.set_app_viewed(&["run".into()], "", true).unwrap();
        assert_eq!(core.app_viewed("run").unwrap(), (true, false));
        assert!(!core.app_viewed("other").unwrap().0);
        core.set_app_viewed(&["run".into()], "legacy", false)
            .unwrap();
        assert_eq!(core.app_viewed("run").unwrap(), (true, true));
        core.leave_app("legacy").unwrap();
        assert_eq!(core.app_viewed("run").unwrap(), (true, false));
        let path = core.viewer_path("");
        let mut old: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        old.as_object_mut().unwrap().remove("input_recorded_first");
        crate::atomic_json(&path, &old).unwrap();
        assert_eq!(core.app_viewed("run").unwrap(), (true, true));
        core.set_app_viewed(&[], "", true).unwrap();
        assert!(!core.app_viewed("run").unwrap().0);
    }
}
