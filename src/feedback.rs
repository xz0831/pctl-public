//! `pctl feedback`: one local note about what pctl did wrong, for the people who build pctl.
//!
//! A note is a JSON file under `<state>/feedback/`; nothing here talks to a network by itself.
//! Every failed pctl command appends one line to `<state>/feedback/errors.log` (its arguments
//! never), so a note can carry the caller's latest error. With `[feedback] to` in config.toml,
//! `pctl feedback` sends one short `msg` after writing the file.
use crate::app::keys::{config_path, section};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

/// A note is one line of text; 16 KiB is already far past that.
pub const MAX_TEXT: usize = 16 * 1024;
/// errors.log is capped around here, newest lines kept (`append_capped`).
const MAX_LOG: u64 = 256 * 1024;
/// One log field never needs more than this many characters.
const MAX_FIELD: usize = 300;
/// What a failed command tells an agent caller.
pub const HINT: &str = "PCTL problem? pctl feedback \"<what you expected>\"";

/// `[feedback]` from config.toml.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Config {
    /// A `msg` address notified after a note is written.
    pub to: Option<String>,
    /// The project whose `<project>-main` agent may `--list` and `--done`.
    pub owner_project: Option<String>,
}

impl Config {
    pub fn from_text(text: &str) -> Config {
        let keys = section(text, "feedback");
        let get = |k: &str| {
            keys.iter()
                .rev()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
                .filter(|v| !v.is_empty())
        };
        Config {
            to: get("to"),
            owner_project: get("owner_project"),
        }
    }
    pub fn load() -> Config {
        config_path()
            .and_then(|p| fs::read_to_string(p).ok())
            .map(|t| Config::from_text(&t))
            .unwrap_or_default()
    }
}

pub fn dir(state: &Path) -> PathBuf {
    state.join("feedback")
}
pub fn log_path(state: &Path) -> PathBuf {
    dir(state).join("errors.log")
}

/// One log line: control characters (tabs too) become spaces, and the text is capped.
fn field(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_FIELD)
        .collect()
}

/// Who is asking: `person`, else `<project>/<session name>` for an agent of this state whose
/// `PCTL_AGENT_ID` the registry knows, and that session's harness when it is one.
pub fn caller(state: &Path) -> (String, Option<String>) {
    let agent = std::env::var("PCTL_AGENT_ID")
        .ok()
        .filter(|a| !a.is_empty());
    caller_in(state, agent.as_deref())
}

fn caller_in(state: &Path, agent: Option<&str>) -> (String, Option<String>) {
    let Some(agent) = agent else {
        return ("person".into(), None);
    };
    let found = fs::read_to_string(state.join("registry.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<crate::Registry>(&t).ok())
        .and_then(|r| {
            let a = r.agents.iter().find(|a| a.id == agent)?;
            let project = r
                .projects
                .iter()
                .find(|p| p.id == a.project_id)?
                .name
                .clone();
            let core = crate::Core {
                state: state.into(),
                tmux: std::env::var_os("PCTL_TMUX").unwrap_or_default().into(),
                allow_shell_creation: false,
            };
            let (name, harness) = match crate::action::Actor::resolve(&core, &r, agent) {
                crate::action::Actor::Child { process, .. } => (
                    format!(
                        "{} (child {}, pid {})",
                        a.name, process.program, process.pid
                    ),
                    process.program.to_string(),
                ),
                crate::action::Actor::Detached { process, .. } => (
                    format!(
                        "{} (detached {}, pid {})",
                        a.name, process.program, process.pid
                    ),
                    process.program,
                ),
                crate::action::Actor::Agent { .. } => {
                    (a.name.clone(), crate::session::harness(&a.argv).to_string())
                }
                _ => return None,
            };
            Some((project, name, harness))
        });
    match found {
        Some((project, name, harness)) => (
            format!("{project}/{name}"),
            Some(harness).filter(|h| !h.is_empty()),
        ),
        // The registry is gone or no longer knows the caller: keep the ID, never the person.
        None => (format!("unbound/{agent}"), None),
    }
}

fn create_dir(path: &Path) -> Result<()> {
    if !path.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
    }
    Ok(())
}

/// The record as written and printed.
fn record(
    state: &Path,
    text: &str,
    by: &str,
    harness: Option<&str>,
    at: &str,
    with_last_error: bool,
) -> Value {
    let mut record = json!({
        "text": text,
        "at": at,
        "host": crate::bridge::hostname(),
        "pctl": crate::VERSION,
        "by": by,
        "harness": harness,
    });
    if with_last_error {
        record["last_error"] = json!(last_error(state, by));
    }
    record
}

fn check(text: &str) -> Result<()> {
    ensure!(
        !text.trim().is_empty(),
        "usage: pctl feedback <text> | --file <path> | - (standard input) | --list [--json] | --done <file> [--note <text>]"
    );
    ensure!(
        text.len() <= MAX_TEXT,
        "feedback text is {} bytes; the limit is {MAX_TEXT} (one line, please)",
        text.len()
    );
    Ok(())
}

/// Writes one note and returns its record and path.
pub fn write(state: &Path, text: &str, with_last_error: bool) -> Result<(Value, PathBuf)> {
    check(text)?;
    let at = crate::utc_now();
    let (by, harness) = caller(state);
    let record = record(state, text, &by, harness.as_deref(), &at, with_last_error);
    let folder = dir(state);
    create_dir(&folder)?;
    let base = at.replace(['-', ':'], "");
    let mut path = folder.join(format!("{base}.json"));
    let mut n = 1;
    while path.exists() {
        path = folder.join(format!("{base}-{n}.json"));
        n += 1;
    }
    write_record(&path, &record)?;
    Ok((record, path))
}

/// 0600 and complete before it has the record's name.
fn write_record(path: &Path, record: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(record)?;
    bytes.push(b'\n');
    Ok(crate::atomic::write(
        path,
        &bytes,
        0o600,
        crate::atomic::Flush::No,
    )?)
}

/// Every record, newest first. The UTC file name sorts newest first as a string.
pub fn list(state: &Path) -> Result<Vec<Value>> {
    let folder = dir(state);
    let mut out = Vec::new();
    if folder.is_dir() {
        for entry in fs::read_dir(&folder)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".json") {
                continue;
            }
            out.push(match read_record(&entry.path()) {
                Ok(mut v) => {
                    v["file"] = json!(name);
                    v
                }
                // Junk in the folder stays visible to the person listing it.
                Err(e) => json!({"file": name, "error": format!("{e:#}")}),
            });
        }
    }
    out.sort_by(|a, b| b["file"].as_str().cmp(&a["file"].as_str()));
    Ok(out)
}

fn read_record(path: &Path) -> Result<Value> {
    Ok(serde_json::from_str(&fs::read_to_string(path)?)?)
}

/// Housekeeping keeps the same run-identity checks as other session commands.
pub fn housekeeping_allowed(core: &crate::Core) -> Result<()> {
    crate::action::Actor::from_env(core).require_session(core)
}

/// Moves one record to `done/`, with who did it and an optional note.
pub fn done(state: &Path, file: &str, note: Option<&str>) -> Result<Value> {
    ensure!(
        !file.is_empty()
            && Path::new(file)
                .file_name()
                .is_some_and(|n| n == std::ffi::OsStr::new(file)),
        "usage: pctl feedback --done <file name from --list> [--note <text>]"
    );
    let from = dir(state).join(file);
    let mut record = read_record(&from).context("no such record")?;
    let (by, _) = caller(state);
    record["done"] = json!({"at": crate::utc_now(), "by": by, "note": note});
    let done_dir = dir(state).join("done");
    create_dir(&done_dir)?;
    let target = done_dir.join(file);
    write_record(&target, &record)?;
    fs::remove_file(&from)?;
    Ok(json!({"done": file, "path": target, "note": note}))
}

/// The caller's most recent failed command, or null. The log holds no arguments.
pub fn last_error(state: &Path, by: &str) -> Option<Value> {
    let text = fs::read_to_string(log_path(state)).ok()?;
    let line = text
        .lines()
        .rev()
        .find(|l| l.split('\t').nth(4) == Some(by))?;
    let mut f = line.split('\t');
    Some(json!({
        "at": f.next(),
        "command": f.next(),
        "exit_code": f.next().and_then(|c| c.parse::<i32>().ok()),
        "message": f.next(),
    }))
}

/// One line per failed command: UTC, the subcommand path, the exit code, the first line of the
/// error and the caller. Never the arguments. Best effort: a failure here is not reported, and
/// the hint line for an agent caller is the return value.
pub fn note_failure(state: &Path, command: &str, exit_code: i32, error: &str) -> Option<String> {
    let (by, _) = caller(state);
    // A state the command refused (a `--state` that is not an existing directory) is never
    // created just to hold a log line: the failing path stays exactly as the caller left it.
    if state.is_dir() {
        let _ = create_dir(&dir(state));
        crate::append_capped(
            &log_path(state),
            failure_line(command, exit_code, error, &by).trim_end(),
            MAX_LOG,
        );
    }
    std::env::var_os("PCTL_AGENT_ID").map(|_| HINT.to_string())
}

fn failure_line(command: &str, exit_code: i32, error: &str, by: &str) -> String {
    format!(
        "{}\t{}\t{exit_code}\t{}\t{}",
        crate::utc_now(),
        field(command),
        field(error.lines().next().unwrap_or_default()),
        field(by)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn state() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn record_fields_and_permissions() {
        let d = state();
        let at = "2026-10-18T09:12:34Z";
        let r = record(d.path(), "one line", "p/main", Some("claude"), at, true);
        for key in ["text", "at", "host", "pctl", "by", "harness", "last_error"] {
            assert!(r.get(key).is_some(), "missing {key}");
        }
        assert_eq!(r["text"], "one line");
        assert_eq!(r["at"], at);
        assert_eq!(r["pctl"], crate::VERSION);
        assert_eq!(r["by"], "p/main");
        assert_eq!(r["harness"], "claude");
        assert_eq!(r["last_error"], Value::Null);

        let (_, path) = write(d.path(), "kept", false).unwrap();
        assert_eq!(
            path.parent().unwrap(),
            d.path().join("feedback"),
            "the note is a file in feedback/"
        );
        assert!(path.to_string_lossy().ends_with(".json"), "{path:?}");
        assert_eq!(mode(&dir(d.path())), 0o700);
        assert_eq!(mode(&path), 0o600);
        let (_, second) = write(d.path(), "kept again", false).unwrap();
        assert_ne!(path, second, "two notes in the same second get two names");
        assert_eq!(list(d.path()).unwrap().len(), 2);
    }

    #[test]
    fn caller_is_person_or_project_name_with_harness() {
        let d = state();
        assert_eq!(caller_in(d.path(), None).0, "person");
        assert_eq!(caller_in(d.path(), Some("A1")).0, "unbound/A1");
        let mut r = crate::Registry::default();
        r.projects.push(crate::Project {
            main_agent_id: None,
            extra: Default::default(),
            id: "P1".into(),
            name: "demo".into(),
            root: "/tmp/demo".into(),
        });
        for (id, name, argv) in [
            ("A1", "worker", vec!["/bin/claude"]),
            ("A2", "plain", vec!["/bin/sh"]),
        ] {
            r.agents.push(crate::Agent {
                registered_at: None,
                extra: Default::default(),
                id: id.into(),
                project_id: "P1".into(),
                name: name.into(),
                cwd: "/tmp/demo".into(),
                argv: argv.into_iter().map(String::from).collect(),
                adapter: "generic".into(),
                input_mode: "native".into(),
                conversation: None,
                protected: false,
                worktree: None,
                started_by: None,
                task: None,
                read: vec![],
            });
            r.runs.push(
                serde_json::from_value(json!({
                    "id": format!("run-{id}"), "agent_id": id, "project_id": "P1",
                    "server_instance": "server", "session": "$1", "pane": "%1", "window": "@1",
                    "pid": std::process::id().to_string(), "process_start": "test", "started_at": 0
                }))
                .unwrap(),
            );
        }
        fs::write(
            d.path().join("registry.json"),
            serde_json::to_string(&r).unwrap(),
        )
        .unwrap();
        let (by, harness) = caller_in(d.path(), Some("A1"));
        assert_eq!(
            (by.as_str(), harness.as_deref()),
            ("demo/worker", Some("claude"))
        );
        let (by, harness) = caller_in(d.path(), Some("A2"));
        assert_eq!((by.as_str(), harness), ("demo/plain", None));
        assert_eq!(caller_in(d.path(), Some("gone")).0, "unbound/gone");
    }

    #[test]
    fn text_over_sixteen_kib_is_refused() {
        assert!(check(&"x".repeat(MAX_TEXT)).is_ok());
        let too_long = "x".repeat(MAX_TEXT + 1);
        let e = format!("{:#}", check(&too_long).unwrap_err());
        assert!(e.contains("16384"), "{e}");
        assert!(check("   \n").is_err(), "an empty note is a usage error");
        let d = state();
        assert!(write(d.path(), &too_long, false).is_err());
        assert!(!dir(d.path()).exists(), "a refused note writes nothing");
    }

    #[test]
    fn errors_log_keeps_the_newest_bounded() {
        let d = state();
        let path = log_path(d.path());
        for _ in 0..2000 {
            note_failure(d.path(), "tell", 5, &"y".repeat(200));
        }
        let size = fs::metadata(&path).unwrap().len();
        assert!(size <= MAX_LOG && size > 0, "{size} bytes kept");
        note_failure(d.path(), "session prompt", 2, "the newest one");
        let kept = fs::read_to_string(&path).unwrap();
        assert!(
            kept.lines().all(|l| l.split('\t').count() == 5),
            "whole lines only"
        );
        assert!(
            kept.lines().last().unwrap().contains("the newest one"),
            "the newest line is kept"
        );
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn a_failed_command_logs_no_arguments() {
        // What `msg nosuch "secret text"` produces: the reason, never the text itself.
        let line = failure_line("tell", 5, "not_sent: nosuch", "panel/worker");
        let fields: Vec<&str> = line.trim_end().split('\t').collect();
        assert_eq!(fields.len(), 5, "{fields:?}");
        assert_eq!(
            (&fields[1], fields[2], fields[3], fields[4]),
            (&"tell", "5", "not_sent: nosuch", "panel/worker")
        );
        assert!(
            fields[0].starts_with("20") && fields[0].ends_with('Z'),
            "{}",
            fields[0]
        );
        // One line, whatever the error text holds, and no arguments ever.
        let messy = failure_line("session prompt", 2, "first\tline\nsecond line", "person");
        assert_eq!(messy.matches('\t').count(), 4, "{messy:?}");
        assert!(
            messy.contains("first line") && !messy.contains("second"),
            "{messy:?}"
        );

        let d = state();
        note_failure(d.path(), "tell", 5, "not_sent: nosuch");
        let text = fs::read_to_string(log_path(d.path())).unwrap();
        assert!(!text.contains("secret text"));
        assert_eq!(text.lines().count(), 1);
        assert_eq!(
            text.split('\t').nth(4).unwrap().trim_end(),
            caller(d.path()).0
        );
        // The caller's own latest line is the one a note carries.
        let mine = caller(d.path()).0;
        assert_eq!(last_error(d.path(), &mine).unwrap()["command"], "tell");
        assert!(last_error(d.path(), "someone-else").is_none());
        // A state the caller got wrong is never created just to hold a log line.
        let missing = d.path().join("not-there");
        note_failure(&missing, "tell", 5, "not_sent: nosuch");
        assert!(!missing.exists(), "{}", missing.display());
    }

    #[test]
    fn config_sections() {
        let c = Config::from_text(
            "# comment\n[feedback]\nto = \"server:proj-main\"\nowner_project = \"proj\"\n[tell]\nhost = \"x\"\n",
        );
        assert_eq!(c.to.as_deref(), Some("server:proj-main"));
        assert_eq!(c.owner_project.as_deref(), Some("proj"));
        assert_eq!(
            Config::from_text("[tell]\nhost = \"x\"\n"),
            Config::default()
        );
        assert_eq!(Config::from_text("[feedback]\nto = \"\"\n").to, None);
    }
}
