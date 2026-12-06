//! Scheduled prompts use the same editor guards as a person sending `session prompt`.
use crate::{Core, app::keys::config_path, atomic_json, now, session::plain};
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    fs::File,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

#[derive(clap::Subcommand)]
pub enum Command {
    /// Observe due/running jobs; a second concurrent tick does nothing.
    Tick,
    /// Each configured job's persistent state and next scheduled time (Unix seconds).
    List,
    /// Run a job now.
    Run { name: String },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Job {
    name: String,
    session: String,
    prompt: Option<String>,
    prompt_file: Option<String>,
    continue_prompt: String,
    when: When,
    #[serde(default)]
    start_if_stopped: bool,
    done_log: Option<String>,
    done_marker: Option<String>,
    #[serde(default = "timeout_minutes")]
    progress_timeout_minutes: u64,
}
fn timeout_minutes() -> u64 {
    60
}
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct When {
    weekly: Option<String>,
    daily: Option<String>,
    after_rest_minutes: Option<u64>,
}
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    notify: Option<String>,
    #[serde(rename = "run_allow")]
    _run_allow: Vec<String>,
    limit_patterns: std::collections::BTreeMap<String, Vec<String>>,
    #[serde(skip)]
    jobs: Vec<Job>,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            notify: None,
            _run_allow: vec![],
            jobs: vec![],
            limit_patterns: [(
                "claude".into(),
                vec![
                    "You've hit your weekly limit · resets {reset}".into(),
                    "/upgrade or /usage-credits to finish what you’re working on.".into(),
                    "Use your limit reset to reset it now: clau.de/reset".into(),
                ],
            )]
            .into(),
        }
    }
}

// Like the other config readers, this accepts one value per line, not the whole TOML language.
fn uncomment(line: &str) -> &str {
    let mut quote = None;
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if quote == Some('"') && c == '\\' {
            escaped = true;
            continue;
        }
        if quote == Some(c) {
            quote = None;
        } else if quote.is_none() {
            if c == '#' {
                return &line[..i];
            }
            if c == '\'' || c == '"' {
                quote = Some(c);
            }
        }
    }
    line
}
fn value(text: &str) -> Result<Value> {
    let text = text.trim();
    if let Some(s) = text.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return Ok(Value::String(s.into()));
    }
    serde_json::from_str(text).context(
        "jobs: use quoted strings, double-quoted string arrays, integers or booleans on one line",
    )
}
impl Config {
    fn from_text(text: &str) -> Result<Self> {
        let mut settings = serde_json::Map::new();
        let mut jobs: Vec<serde_json::Map<String, Value>> = vec![];
        let mut section = "";
        for raw in text.lines() {
            let line = uncomment(raw).trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('[') {
                section = line;
                if line == "[[jobs]]" {
                    jobs.push(Default::default());
                }
                continue;
            }
            if !matches!(
                section,
                "[jobs]" | "[[jobs]]" | "[jobs.when]" | "[jobs.limit_patterns]"
            ) {
                continue;
            }
            let (key, raw) = line.split_once('=').context("jobs: expected key = value")?;
            let key = key.trim();
            let raw = raw.trim();
            if section == "[jobs]" {
                ensure!(
                    settings.insert(key.into(), value(raw)?).is_none(),
                    "jobs: duplicate setting {key}"
                );
            } else if section == "[jobs.limit_patterns]" {
                ensure!(
                    matches!(key, "claude" | "codex" | "opencode"),
                    "jobs: unknown harness {key}"
                );
                let patterns = settings
                    .entry("limit_patterns")
                    .or_insert_with(|| json!({}));
                ensure!(
                    patterns.get(key).is_none(),
                    "jobs: duplicate limit patterns"
                );
                patterns[key] = value(raw)?;
            } else {
                let job = jobs
                    .last_mut()
                    .context("jobs.when requires a preceding [[jobs]]")?;
                if section == "[jobs.when]" {
                    let when = job.entry("when").or_insert_with(|| json!({}));
                    ensure!(when.get(key).is_none(), "jobs: duplicate schedule key");
                    when[key] = value(raw)?;
                } else {
                    let v = if key == "when" {
                        let body = raw
                            .strip_prefix('{')
                            .and_then(|s| s.strip_suffix('}'))
                            .context("jobs: when is an inline table or [jobs.when]")?;
                        let (k, v) = body.split_once('=').context("jobs: missing schedule")?;
                        json!({k.trim(): value(v.trim())?})
                    } else {
                        value(raw)?
                    };
                    ensure!(
                        job.insert(key.into(), v).is_none(),
                        "jobs: duplicate key {key}"
                    );
                }
            }
        }
        let mut cfg: Self = serde_json::from_value(Value::Object(settings))?;
        // An override for one harness leaves the other shipped defaults intact.
        for (h, p) in Self::default().limit_patterns {
            cfg.limit_patterns.entry(h).or_insert(p);
        }
        for map in jobs {
            let job: Job = serde_json::from_value(Value::Object(map))?;
            ensure!(
                !job.name.is_empty()
                    && job.name.len() <= 80
                    && job
                        .name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                "jobs: name must contain 1–80 letters, digits, - or _"
            );
            ensure!(
                !cfg.jobs.iter().any(|j| j.name == job.name),
                "jobs: duplicate name {}",
                job.name
            );
            ensure!(
                job.prompt.is_some() != job.prompt_file.is_some(),
                "jobs: choose prompt or prompt_file"
            );
            ensure!(
                !job.session.trim().is_empty()
                    && !job.continue_prompt.trim().is_empty()
                    && job.continue_prompt.len() <= 65536
                    && !job.continue_prompt.contains('\0'),
                "jobs: session and continue_prompt are required"
            );
            ensure!(
                [
                    job.when.weekly.is_some(),
                    job.when.daily.is_some(),
                    job.when.after_rest_minutes.is_some(),
                ]
                .into_iter()
                .filter(|set| *set)
                .count()
                    == 1,
                "jobs: choose exactly one of weekly, daily or after_rest_minutes"
            );
            if let Some(w) = &job.when.weekly {
                weekly_parts(w)?;
            }
            if let Some(clock) = &job.when.daily {
                validate_clock(clock, "daily")?;
            }
            if let Some(n) = job.when.after_rest_minutes {
                minutes(n)?;
            }
            minutes(job.progress_timeout_minutes)?;
            ensure!(
                job.done_marker.as_ref().is_none_or(|s| !s.is_empty()),
                "jobs: empty done_marker"
            );
            cfg.jobs.push(job);
        }
        for patterns in cfg.limit_patterns.values() {
            ensure!(
                patterns
                    .iter()
                    .all(|p| !p.is_empty() && p.matches("{reset}").count() <= 1),
                "jobs: invalid limit pattern"
            );
        }
        Ok(cfg)
    }
    fn load() -> Result<Self> {
        let text = match config_path() {
            Some(p) => match fs::read_to_string(p) {
                Ok(t) => t,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(e) => return Err(e.into()),
            },
            None => String::new(),
        };
        Self::from_text(&text)
    }
}
fn minutes(n: u64) -> Result<u64> {
    ensure!(n > 0, "jobs: minutes must be positive");
    n.checked_mul(60).context("jobs: minutes overflow seconds")
}
fn weekly_parts(s: &str) -> Result<(i64, &str)> {
    let (day, clock) = s.split_once(' ').context("jobs: weekly is Mon 06:00")?;
    let weekday = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
        .iter()
        .position(|d| *d == day)
        .context("jobs: invalid weekday")? as i64
        + 1;
    validate_clock(clock, "weekly")?;
    Ok((weekday, clock))
}
fn validate_clock(clock: &str, schedule: &str) -> Result<()> {
    let (h, m) = clock
        .split_once(':')
        .with_context(|| format!("jobs: {schedule} needs HH:MM"))?;
    ensure!(
        h.len() == 2
            && m.len() == 2
            && h.bytes().chain(m.bytes()).all(|b| b.is_ascii_digit())
            && h.parse::<u8>().is_ok_and(|h| h < 24)
            && m.parse::<u8>().is_ok_and(|m| m < 60),
        "jobs: invalid {schedule} clock; use HH:MM (00:00–23:59)"
    );
    Ok(())
}
fn date(args: &[String], tz: Option<&str>) -> Result<String> {
    let mut cmd = crate::child_command("date");
    cmd.args(args).env("LC_ALL", "C");
    if let Some(tz) = tz {
        cmd.env("TZ", tz);
    }
    let out = cmd.output()?;
    ensure!(out.status.success(), "jobs: date could not parse the time");
    Ok(String::from_utf8(out.stdout)?.trim().into())
}
fn format_time(at: u64, format: &str, tz: Option<&str>) -> Result<String> {
    if cfg!(target_os = "macos") {
        date(&["-r".into(), at.to_string(), format.into()], tz)
    } else {
        date(&["-d".into(), format!("@{at}"), format.into()], tz)
    }
}
fn parse_time(text: &str, format: &str, tz: Option<&str>) -> Result<u64> {
    let args = if cfg!(target_os = "macos") {
        vec![
            "-j".into(),
            "-f".into(),
            format.into(),
            text.into(),
            "+%s".into(),
        ]
    } else {
        vec!["-d".into(), text.into(), "+%s".into()]
    };
    date(&args, tz)?
        .parse()
        .context("jobs: time is outside Unix seconds")
}
fn weekly(s: &str, at: u64, tz: Option<&str>) -> Result<(u64, u64)> {
    let (wanted, clock) = weekly_parts(s)?;
    calendar(clock, Some(wanted), at, tz)
}
fn calendar(clock: &str, weekday: Option<i64>, at: u64, tz: Option<&str>) -> Result<(u64, u64)> {
    let today = format_time(at, "+%Y-%m-%d %u", tz)?;
    let (ymd, day) = today.split_once(' ').context("jobs: invalid local date")?;
    let day: i64 = day.parse()?;
    let noon = parse_time(&format!("{ymd} 12:00:00"), "%Y-%m-%d %H:%M:%S", tz)?;
    let period = if weekday.is_some() { 7 } else { 1 };
    let offset = weekday.map_or(0, |wanted| (wanted - day).rem_euclid(7));
    let occurrence = |days: i64| -> Result<u64> {
        let shifted = noon
            .checked_add_signed(days * 86400)
            .context("jobs: schedule time overflow")?;
        let ymd = format_time(shifted, "+%Y-%m-%d", tz)?;
        let parsed = parse_time(&format!("{ymd} {clock}:00"), "%Y-%m-%d %H:%M:%S", tz);
        if weekday.is_some() {
            return parsed;
        }
        let wanted = format!("{ymd} {clock}");
        if let Ok(time) = parsed
            && format_time(time, "+%Y-%m-%d %H:%M", tz)? == wanted
        {
            return Ok(time);
        }
        // Find the first real minute after a missing local time, rather than date's normalization.
        let mut low = shifted.saturating_sub(86400) / 60;
        let mut high = shifted
            .checked_add(86400)
            .context("jobs: schedule time overflow")?
            / 60;
        while low < high {
            let mid = low + (high - low) / 2;
            if format_time(mid * 60, "+%Y-%m-%d %H:%M", tz)? < wanted {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        Ok(low * 60)
    };
    let candidate = occurrence(offset)?;
    if candidate <= at {
        Ok((candidate, occurrence(offset + period)?))
    } else {
        Ok((occurrence(offset - period)?, candidate))
    }
}
fn reset_time(text: &str, at: u64) -> Option<u64> {
    if let Ok(n) = text.trim().parse() {
        return Some(n);
    }
    let (text, tz) = match text.trim().rsplit_once(" (") {
        Some((t, zone)) => (t, Some(zone.strip_suffix(')')?)),
        None => (text.trim(), None),
    };
    if text.contains('T') {
        return parse_time(text, "%Y-%m-%dT%H:%M:%SZ", Some("UTC")).ok();
    }
    let year = format_time(at, "+%Y", tz).ok()?.parse::<u32>().ok()?;
    let (day, clock) = text.split_once(" at ")?;
    let parse = |year| parse_time(&reset_datetime(year, day, clock)?, "%Y-%m-%d %H:%M:%S", tz).ok();
    let candidate = parse(year)?;
    if at.saturating_sub(candidate) > 180 * 86400 {
        parse(year.checked_add(1)?)
    } else {
        Some(candidate)
    }
}
fn reset_datetime(year: u32, day: &str, clock: &str) -> Option<String> {
    let mut parts = day.split_whitespace();
    let month_name = parts.next()?;
    let day: u8 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|m| m.eq_ignore_ascii_case(month_name))?
        + 1;
    let days = match month {
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if day == 0 || day > days {
        return None;
    }
    let lower = clock.to_ascii_lowercase();
    let pm = lower.ends_with("pm");
    let hm = lower
        .strip_suffix("am")
        .or_else(|| lower.strip_suffix("pm"))?;
    let (hour, minute) = hm.split_once(':').unwrap_or((hm, "00"));
    let h: u8 = hour.parse().ok()?;
    let m: u8 = minute.parse().ok()?;
    if !(1..=12).contains(&h) || m > 59 {
        return None;
    }
    let h = h % 12 + if pm { 12 } else { 0 };
    Some(format!("{year:04}-{month:02}-{day:02} {h:02}:{m:02}:00"))
}
fn limit(patterns: &[String], screen: &str, at: u64) -> Option<Option<u64>> {
    for row in screen.lines() {
        for p in patterns {
            if let Some((before, after)) = p.split_once("{reset}") {
                if let Some((_, tail)) = row.split_once(before)
                    && let Some(reset) = tail.strip_suffix(after)
                {
                    return Some(reset_time(reset.trim(), at));
                }
            } else if row.contains(p) {
                return Some(None);
            }
        }
    }
    None
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    status: String,
    run_id: Option<String>,
    session_run_id: Option<String>,
    started_at: Option<u64>,
    finished_at: Option<u64>,
    last_scheduled_at: Option<u64>,
    last_rest_since: Option<u64>,
    retry_at: Option<u64>,
    failures: u8,
    last_progress_at: u64,
    screen_hash: String,
    log_size: usize,
    log_hash: String,
    log_last_line: Option<String>,
    before_head: Option<String>,
    marker_before: bool,
    done_line: Option<String>,
    error: Option<String>,
    prompt_result: Option<Value>,
    prompt_attempted: bool,
    notify_attempted: bool,
    notification: Option<Value>,
    summary: Option<PathBuf>,
    shown: Option<String>,
}
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn prompt_result(state: &State) -> Result<()> {
    let result = state
        .prompt_result
        .as_ref()
        .and_then(|v| v["result"].as_str());
    ensure!(
        matches!(
            result,
            Some("delivered; acceptance unverified" | "queued_typing" | "queued_blocked")
        ),
        "jobs: prompt outcome {}; inspect before any manual retry",
        result.unwrap_or("unknown")
    );
    Ok(())
}
fn read_log(path: &Path) -> Result<Vec<u8>> {
    match fs::File::open(path) {
        Ok(file) => {
            use std::io::Read;
            let mut bytes = vec![];
            file.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
            ensure!(bytes.len() <= 1024 * 1024, "jobs: done log exceeds 1 MiB");
            Ok(bytes)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e.into()),
    }
}
fn resolve(path: &str, cwd: &str) -> PathBuf {
    if let Some(p) = path.strip_prefix("~/") {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(p)
    } else {
        Path::new(cwd).join(path)
    }
}
fn git(core: &Core, cwd: &str, args: &[&str]) -> Result<String> {
    let out = core.command_output(
        crate::child_command("git")
            .args(["--no-pager", "-C", cwd])
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0"),
        None,
    )?;
    ensure!(out.status.success(), "jobs: git command failed");
    Ok(String::from_utf8(out.stdout)?.trim().into())
}
/// PCTL owns generated summaries here; they never enter the runner's repository.
pub(crate) fn summary_dir() -> Result<PathBuf> {
    let data = match std::env::var_os("XDG_DATA_HOME").filter(|s| !s.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(std::env::var_os("HOME").context("jobs: HOME is absent")?)
            .join(".local/share"),
    };
    ensure!(data.is_absolute(), "jobs: XDG_DATA_HOME must be absolute");
    Ok(data.join("pctl/jobs"))
}
pub(crate) fn is_summary(path: &Path) -> bool {
    summary_dir().ok().is_some_and(|dir| {
        fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir())
            && fs::canonicalize(dir).ok().as_deref() == path.parent()
            && path.extension().is_some_and(|e| e == "md")
    })
}
fn prompt(job: &Job, cwd: &str) -> Result<String> {
    let text = match &job.prompt {
        Some(text) => text.clone(),
        None => String::from_utf8(read_log(&resolve(
            job.prompt_file
                .as_deref()
                .context("jobs: missing prompt_file")?,
            cwd,
        ))?)?,
    };
    ensure!(
        !text.trim().is_empty() && text.len() <= 65536 && !text.contains('\0'),
        "jobs: prompt must contain 1–65536 bytes and no NUL"
    );
    Ok(text)
}
impl Core {
    fn jobs_lock(&self) -> Result<Option<File>> {
        let dir = self.state.join("jobs");
        crate::private_dir(&dir)?;
        let path = dir.join("tick.lock");
        if path.symlink_metadata().is_ok() {
            crate::private_path(&path, false)?;
        }
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&path)?;
        match lock.try_lock_exclusive() {
            Ok(()) => Ok(Some(lock)),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
    fn job_path(&self, job: &Job) -> PathBuf {
        self.state.join("jobs").join(format!("{}.json", job.name))
    }
    fn job_state(&self, job: &Job) -> Result<State> {
        match fs::read(self.job_path(job)) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State {
                status: "pending".into(),
                ..Default::default()
            }),
            Err(e) => Err(e.into()),
        }
    }
    fn job_save(&self, job: &Job, state: &State) -> Result<()> {
        atomic_json(&self.job_path(job), state)
    }
    pub fn jobs_command(&self, command: Command) -> Result<Value> {
        let cfg = Config::load()?;
        if matches!(command, Command::Run { .. }) {
            crate::action::Actor::from_env(self).require_session(self)?;
        }
        let _lock = if matches!(command, Command::List) {
            None
        } else {
            let Some(lock) = self.jobs_lock()? else {
                return Ok(json!({"skipped":"another jobs command holds the lock"}));
            };
            Some(lock)
        };
        if let Command::Run { name } = &command {
            ensure!(
                cfg.jobs.iter().any(|j| j.name == *name),
                "jobs: unknown job {name}"
            );
        }
        let at = now();
        let mut results = vec![];
        for job in &cfg.jobs {
            if matches!(&command, Command::Run { name } if *name != job.name) {
                continue;
            }
            let mut state = self.job_state(job)?;
            let times = if let Some(clock) = &job.when.daily {
                calendar(clock, None, at, None).map(Some)
            } else {
                job.when
                    .weekly
                    .as_ref()
                    .map(|w| weekly(w, at, None))
                    .transpose()
            };
            let schedule_error = times.as_ref().err().map(|e| format!("{e:#}"));
            let times = times.ok().flatten();
            if !matches!(command, Command::List) {
                let result = if matches!(state.status.as_str(), "running" | "waiting_for_limit") {
                    self.job_observe(&cfg, job, &mut state, at)
                } else if state.status == "done" && state.shown.is_none() {
                    self.job_summary(job, &mut state)
                } else if schedule_error.is_some() {
                    Ok(())
                } else {
                    let manual = matches!(command, Command::Run { .. });
                    let mut rest_since = None;
                    let due = if manual {
                        true
                    } else if state.status == "stopped" {
                        false
                    } else if let Some((last, _)) = times {
                        state.last_scheduled_at.is_none_or(|t| t < last)
                    } else {
                        let seconds = minutes(
                            job.when
                                .after_rest_minutes
                                .context("jobs: missing rest duration")?,
                        )?;
                        let obs = self.rest_observation(Some(seconds))?;
                        let projects = obs["projects"]
                            .as_array()
                            .context("jobs: missing rest observation")?;
                        if !projects.is_empty() && projects.iter().all(|p| p["eligible"] == true) {
                            let age = projects
                                .iter()
                                .filter_map(|p| p["idle_seconds"].as_u64())
                                .min()
                                .unwrap_or(0);
                            rest_since = obs["observed_at"].as_u64().map(|t| t.saturating_sub(age));
                        }
                        rest_since.is_some() && rest_since != state.last_rest_since
                    };
                    if due {
                        state.last_scheduled_at = times.map(|(last, _)| last);
                        state.last_rest_since = rest_since;
                        self.job_begin(&cfg, job, &mut state, at)
                    } else {
                        Ok(())
                    }
                };
                if let Err(e) = result {
                    state.error = Some(format!("{e:#}"));
                    self.job_failure(job, &mut state, at)?;
                }
                if state.status == "stopped" && !state.notify_attempted {
                    state.notify_attempted = true;
                    self.job_save(job, &state)?;
                    if let Some(to) = &cfg.notify {
                        state.notification = Some(crate::tell::run(self, &crate::tell::Request { to: to.clone(), text: format!("Job {} stopped after two failures: {}. Inspect pctl jobs list before running it again.", job.name, state.error.as_deref().unwrap_or("no progress")), wait: false, context: None, from_line: None, herdr: None }).json());
                    }
                }
                self.job_save(job, &state)?;
            }
            results.push(json!({"name":job.name,"session":job.session,"state":state,"last_run":state.started_at,"next_run":if state.status == "stopped" { None } else { times.map(|(_, next)| next) },"retry_at":state.retry_at,"schedule_error":schedule_error}));
        }
        Ok(json!(results))
    }
    fn job_begin(&self, cfg: &Config, job: &Job, state: &mut State, at: u64) -> Result<()> {
        let last_scheduled_at = state.last_scheduled_at;
        let last_rest_since = state.last_rest_since;
        *state = State {
            status: "running".into(),
            run_id: Some(crate::id()),
            started_at: Some(at),
            last_progress_at: at,
            last_scheduled_at,
            last_rest_since,
            ..Default::default()
        };
        // Persist intent before starting or sending. An interrupted tick never replays a prompt.
        self.job_save(job, state)?;
        let r = self.registry()?;
        let agent = self.by_name(&r, &job.session)?;
        let cwd = agent.cwd.clone();
        let log = read_log(&resolve(job.done_log.as_deref().unwrap_or("LOG.md"), &cwd))?;
        let prompt = prompt(job, &cwd)?;
        state.log_size = log.len();
        state.log_hash = digest(&log);
        state.log_last_line = String::from_utf8_lossy(&log)
            .lines()
            .last()
            .map(String::from);
        state.before_head = git(self, &cwd, &["rev-parse", "--verify", "HEAD"]).ok();
        let mut view = self.session_get(&job.session)?;
        if view["status"] == "stopped" && job.start_if_stopped {
            let start = crate::action::Action::SessionStart {
                target: job.session.clone(),
                new: false,
                immediate: false,
            };
            let auto = crate::action::Actor::Auto { rule: "jobs" };
            view = crate::action::do_action(self, &auto, start).into_result()?;
        }
        state.session_run_id = view["run_id"].as_str().map(String::from);
        ensure!(
            state.session_run_id.is_some(),
            "jobs: session has no running conversation"
        );
        let screen = plain(&self.session_read_raw(&job.session, None)?);
        state.marker_before = job.done_marker.as_ref().is_some_and(|m| screen.contains(m));
        state.screen_hash = digest(screen.as_bytes());
        if let Some(reset) = cfg
            .limit_patterns
            .get(crate::session::harness(&agent.argv))
            .and_then(|p| limit(p, &screen, at))
        {
            state.status = "waiting_for_limit".into();
            state.retry_at = Some(reset.filter(|t| *t > at).unwrap_or(at.saturating_add(300)));
            return self.job_save(job, state);
        }
        state.prompt_attempted = true;
        self.job_save(job, state)?;
        state.prompt_result = Some(self.session_prompt_for_run(
            &job.session,
            state.session_run_id.as_deref(),
            &prompt,
        )?);
        prompt_result(state)?;
        Ok(())
    }
    fn job_failure(&self, job: &Job, state: &mut State, at: u64) -> Result<()> {
        state.failures = state.failures.saturating_add(1);
        state.last_progress_at = at;
        if state.failures >= 2 {
            state.status = "stopped".into();
            state.retry_at = None;
        } else if state.status != "waiting_for_limit" && state.status != "done" {
            state.status = "running".into();
        }
        self.job_save(job, state)
    }
    fn job_observe(&self, cfg: &Config, job: &Job, state: &mut State, at: u64) -> Result<()> {
        let mut view = self.session_get(&job.session)?;
        ensure!(
            state
                .session_run_id
                .as_deref()
                .is_some_and(|id| view["run_id"] == id),
            "jobs: recipient run changed; no prompt sent"
        );
        let screen = plain(&self.session_read_raw(&job.session, None)?);
        let r = self.registry()?;
        let agent = self.by_name(&r, &job.session)?;
        let patterns = cfg
            .limit_patterns
            .get(crate::session::harness(&agent.argv))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let found = limit(patterns, &screen, at);
        if let Some(reset) = found {
            if state.status == "waiting_for_limit" && state.retry_at.is_some_and(|t| at >= t) {
                state.error = Some("limit did not clear at retry time".into());
                self.job_failure(job, state, at)?;
            }
            if state.status != "stopped" {
                state.status = "waiting_for_limit".into();
                if state.retry_at.is_none_or(|t| at >= t) {
                    state.retry_at =
                        Some(reset.filter(|t| *t > at).unwrap_or(at.saturating_add(300)));
                }
            }
            return Ok(());
        }
        if state.status == "waiting_for_limit" {
            if state.retry_at.is_some_and(|t| at < t) {
                return Ok(());
            }
            state.status = "running".into();
            state.retry_at = None;
            state.last_progress_at = at;
            let initial = !state.prompt_attempted;
            state.prompt_attempted = true;
            self.job_save(job, state)?;
            let queued = state.prompt_result.as_ref().is_some_and(|v| {
                v["result"]
                    .as_str()
                    .is_some_and(|r| r.starts_with("queued"))
            }) && crate::tellq::len(&self.state, &job.session) > 0;
            if queued {
                crate::tellq::after_read(self, &mut view);
            } else {
                let text = if initial {
                    prompt(job, &agent.cwd)?
                } else {
                    job.continue_prompt.clone()
                };
                state.prompt_result = Some(self.session_prompt_for_run(
                    &job.session,
                    state.session_run_id.as_deref(),
                    &text,
                )?);
                prompt_result(state)?;
            }
            return Ok(());
        }
        crate::tellq::after_read(self, &mut view);
        let queued = crate::tellq::len(&self.state, &job.session) > 0;
        view = self.session_get(&job.session)?;
        let log = read_log(&resolve(
            job.done_log.as_deref().unwrap_or("LOG.md"),
            &agent.cwd,
        ))?;
        let added =
            if log.len() > state.log_size && digest(&log[..state.log_size]) == state.log_hash {
                String::from_utf8_lossy(&log[state.log_size..])
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty() && log.ends_with(b"\n"))
                    .map(String::from)
            } else {
                None
            };
        let marker = job
            .done_marker
            .as_ref()
            .is_some_and(|m| !state.marker_before && screen.contains(m));
        if job
            .done_marker
            .as_ref()
            .is_some_and(|m| !screen.contains(m))
        {
            state.marker_before = false;
        }
        if !queued && view["status"] == "idle" && (added.is_some() || marker) {
            state.status = "done".into();
            state.done_line = added;
            state.finished_at = Some(at);
            state.failures = 0;
            state.error = None;
            self.job_save(job, state)?;
            return self.job_summary(job, state);
        }
        let hash = digest(screen.as_bytes());
        if hash != state.screen_hash {
            state.screen_hash = hash;
            state.last_progress_at = at;
            state.failures = 0;
        } else if at.saturating_sub(state.last_progress_at)
            >= minutes(job.progress_timeout_minutes)?
        {
            state.error = Some("no progress before progress_timeout_minutes".into());
            self.job_failure(job, state, at)?;
        }
        Ok(())
    }
    fn job_summary(&self, job: &Job, state: &mut State) -> Result<()> {
        let r = self.registry()?;
        let agent = self.by_name(&r, &job.session)?;
        let project = r
            .projects
            .iter()
            .find(|p| p.id == agent.project_id)
            .context("jobs: runner project is gone")?;
        let date = format_time(
            state.started_at.context("jobs: no start time")?,
            "+%Y-%m-%d",
            None,
        )?;
        let name = format!("{}-{date}.md", job.name);
        let fields = state
            .done_line
            .as_deref()
            .map(|line| {
                line.strip_prefix("- ")
                    .unwrap_or(line)
                    .split(" | ")
                    .map(|s| format!("- {}\n", s.replace(['\r', '\n'], " ")))
                    .collect::<String>()
            })
            .unwrap_or_else(|| "- Configured done marker observed.\n".into());
        let stat = match &state.before_head {
            Some(before) => git(
                self,
                &agent.cwd,
                &[
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--stat",
                    &format!("{before}..HEAD"),
                    "--",
                ],
            )?,
            None => "Unavailable: runner directory had no HEAD before the run.".into(),
        };
        let summary = format!(
            "# {} — {date}\n\nRun: {}\n\n{fields}\n## Changes\n\n```text\n{stat}\n```\n",
            job.name,
            state.run_id.as_deref().unwrap_or("unknown")
        );
        let state_path = self.state.join("jobs").join(&name);
        crate::private_write(&state_path, summary.as_bytes())?;
        let dir = summary_dir()?;
        crate::private_dir(&dir)?;
        ensure!(
            !fs::canonicalize(&dir)?.starts_with(&self.state),
            "jobs: summary data folder must be outside state"
        );
        let path = dir.join(name);
        crate::private_write(&path, summary.as_bytes())?;
        state.summary = Some(state_path);
        let doc = self.doc_show(
            &path,
            Some(&format!("{} result", job.name)),
            None,
            Some(&project.id),
            None,
        )?;
        state.shown = Some(doc.id);
        state.failures = 0;
        state.error = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const CONFIG: &str = r#"
[jobs]
notify = "ops"
run_allow = ["ops"]
[jobs.limit_patterns]
codex = ["quota resets {reset}"]
[[jobs]]
name = "tidy"
session = "memory"
prompt = "read TIDY.md # this is prompt text"
continue_prompt = 'Continue the run.'
when = { weekly = "Mon 06:00" }
"#;
    #[test]
    fn config_validates_schedules_names_and_literals() {
        let cfg = Config::from_text(CONFIG).unwrap();
        assert_eq!(cfg.jobs.len(), 1);
        assert!(
            cfg.jobs[0]
                .prompt
                .as_ref()
                .unwrap()
                .ends_with("prompt text")
        );
        assert!(cfg.limit_patterns.contains_key("claude"));
        assert_eq!(cfg.limit_patterns["codex"], ["quota resets {reset}"]);
        for (from, to) in [
            ("tidy", "../tidy"),
            ("Mon 06:00", "Mon 24:00"),
            ("Mon 06:00", "mon 06:00"),
            (
                "when = { weekly = \"Mon 06:00\" }",
                "when = { after_rest_minutes = 0 }",
            ),
            (
                "when = { weekly = \"Mon 06:00\" }",
                "when = { after_rest_minutes = 18446744073709551615 }",
            ),
        ] {
            assert!(
                Config::from_text(&CONFIG.replace(from, to)).is_err(),
                "{to}"
            );
        }
        let table = CONFIG.replace(
            "when = { weekly = \"Mon 06:00\" }",
            "[jobs.when]\nafter_rest_minutes = 15",
        );
        assert_eq!(
            Config::from_text(&table).unwrap().jobs[0]
                .when
                .after_rest_minutes,
            Some(15)
        );
        assert!(Config::from_text(&format!("{CONFIG}\n[[jobs]]\nname = \"tidy\"\nsession = \"x\"\nprompt = \"x\"\ncontinue_prompt = \"x\"\nwhen = {{ weekly = \"Tue 01:00\" }}")).is_err());
        assert_eq!(minutes(u64::MAX / 60).unwrap(), u64::MAX / 60 * 60);
        assert!(minutes(0).is_err());
        assert!(minutes(u64::MAX).is_err());
    }
    #[test]
    fn daily_config_requires_one_schedule_and_a_clock() {
        let daily = CONFIG.replace("weekly = \"Mon 06:00\"", "daily = \"06:00\"");
        assert_eq!(
            Config::from_text(&daily).unwrap().jobs[0]
                .when
                .daily
                .as_deref(),
            Some("06:00")
        );
        for when in [
            "[jobs.when]\ndaily = \"06:00\"",
            "[jobs.when]\ndaily = \"00:00\"",
            "[jobs.when]\ndaily = \"23:59\"",
        ] {
            assert!(
                Config::from_text(&CONFIG.replace("when = { weekly = \"Mon 06:00\" }", when))
                    .is_ok()
            );
        }
        for when in [
            "[jobs.when]\ndaily = \"06:00\"\nweekly = \"Mon 06:00\"",
            "[jobs.when]\ndaily = \"06:00\"\nafter_rest_minutes = 30",
            "[jobs.when]\ndaily = \"06:00\"\nweekly = \"Mon 06:00\"\nafter_rest_minutes = 30",
        ] {
            let err = Config::from_text(&CONFIG.replace("when = { weekly = \"Mon 06:00\" }", when))
                .unwrap_err();
            assert!(err.to_string().contains("choose exactly one"), "{err}");
        }
        assert!(
            Config::from_text(&CONFIG.replace("when = { weekly = \"Mon 06:00\" }", "[jobs.when]"))
                .is_err()
        );
        for clock in [
            "25:00", "6am", "6:00", "06:60", "06:00:00", "+6:00", "06:+0",
        ] {
            let err = Config::from_text(&daily.replace("06:00", clock)).unwrap_err();
            assert!(err.to_string().contains("daily"), "{err}");
        }
    }
    #[test]
    fn daily_crosses_midnight_year_and_local_dst() {
        for (zone, clock, local) in [
            ("Asia/Tokyo", "00:05", "2027-01-01 00:05:00"),
            ("America/New_York", "06:00", "2026-03-08 06:00:00"),
            ("America/New_York", "06:00", "2026-11-01 06:00:00"),
        ] {
            let tz = Some(zone);
            let parse = |s| parse_time(s, "%Y-%m-%d %H:%M:%S", tz).unwrap();
            let at = parse(local);
            let (last, next) = calendar(clock, None, at, tz).unwrap();
            assert_eq!(last, at);
            assert_eq!(calendar(clock, None, at - 1, tz).unwrap().1, at);
            let prior = calendar(clock, None, at - 1, tz).unwrap().0;
            let span = next - prior;
            assert!((47 * 3600..=49 * 3600).contains(&span));
            for t in [prior, next] {
                assert_eq!(format_time(t, "+%H:%M", tz).unwrap(), clock);
            }
            if zone == "Asia/Tokyo" {
                assert_eq!(prior, parse("2026-12-31 00:05:00"));
                assert_eq!(next, parse("2027-01-02 00:05:00"));
            } else if local.contains("03-08") {
                assert_eq!(at - prior, 23 * 3600);
                assert_eq!(next - at, 24 * 3600);
            } else {
                assert_eq!(at - prior, 25 * 3600);
                assert_eq!(next - at, 24 * 3600);
            }
        }
    }
    #[test]
    fn daily_gap_runs_at_the_first_valid_minute() {
        let tz = Some("America/New_York");
        let parse = |s| parse_time(s, "%Y-%m-%d %H:%M:%S", tz).unwrap();
        let gap = parse("2026-03-08 03:00:00");
        let prior = parse("2026-03-07 02:30:00");
        let next = parse("2026-03-09 02:30:00");
        for (at, expected) in [
            (parse("2026-03-07 12:00:00"), (prior, gap)),
            (gap - 1, (prior, gap)),
            (gap, (gap, next)),
            (parse("2026-03-08 12:00:00"), (gap, next)),
            (parse("2026-03-09 01:00:00"), (gap, next)),
        ] {
            assert_eq!(calendar("02:30", None, at, tz).unwrap(), expected);
        }
    }
    #[test]
    fn weekly_crosses_midnight_and_year_and_uses_local_dst() {
        let tz = Some("Asia/Tokyo");
        let parse = |s| parse_time(s, "%Y-%m-%d %H:%M:%S", tz).unwrap();
        let monday = parse("2026-10-19 00:05:00");
        let (last, next) = weekly("Mon 00:05", monday - 1, tz).unwrap();
        assert_eq!(last, parse("2026-10-12 00:05:00"));
        assert_eq!(next, monday);
        assert_eq!(
            weekly("Mon 00:05", monday, tz).unwrap(),
            (monday, parse("2026-10-26 00:05:00"))
        );
        assert_eq!(
            weekly("Fri 00:05", parse("2027-01-01 00:04:59"), tz)
                .unwrap()
                .1,
            parse("2027-01-01 00:05:00")
        );
        let tz = Some("America/New_York");
        let at = parse_time("2026-03-08 00:00:00", "%Y-%m-%d %H:%M:%S", tz).unwrap();
        let (_, next) = weekly("Mon 06:00", at, tz).unwrap();
        assert_eq!(
            format_time(next, "+%Y-%m-%d %H:%M %z", tz).unwrap(),
            "2026-03-09 06:00 -0400"
        );
    }
    #[test]
    fn reset_datetime_uses_the_same_numeric_input_on_every_platform() {
        assert_eq!(
            reset_datetime(2026, "Oct 20", "3pm").as_deref(),
            Some("2026-10-20 15:00:00")
        );
        for (month, name) in [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ]
        .iter()
        .enumerate()
        {
            assert_eq!(
                reset_datetime(2026, &format!("{name} 1"), "12am"),
                Some(format!("2026-{:02}-01 00:00:00", month + 1))
            );
        }
        assert_eq!(
            reset_datetime(2024, "Feb 29", "12:30pm").as_deref(),
            Some("2024-02-29 12:30:00")
        );
        assert!(reset_datetime(2000, "Feb 29", "3pm").is_some());
        assert!(reset_datetime(2100, "Feb 29", "3pm").is_none());
        for (day, clock) in [
            ("Feb 29", "3pm"),
            ("Apr 31", "3pm"),
            ("Oct 0", "3pm"),
            ("Oct 32", "3pm"),
            ("unknown 20", "3pm"),
            ("Oct 20 extra", "3pm"),
            ("Oct 20", "0pm"),
            ("Oct 20", "13pm"),
            ("Oct 20", "3:60pm"),
        ] {
            assert_eq!(reset_datetime(2026, day, clock), None, "{day} at {clock}");
        }
    }
    #[test]
    fn claude_limit_parses_zone_and_only_matches_literal_patterns() {
        let cfg = Config::default();
        let at = parse_time(
            "2026-10-19 20:00:00",
            "%Y-%m-%d %H:%M:%S",
            Some("Asia/Tokyo"),
        )
        .unwrap();
        let screen = "You've hit your weekly limit · resets Oct 20 at 3pm (Asia/Tokyo)\n/upgrade or /usage-credits to finish what you’re working on.\nUse your limit reset to reset it now: clau.de/reset";
        let retry = limit(&cfg.limit_patterns["claude"], screen, at)
            .unwrap()
            .unwrap();
        assert_eq!(retry, 1_792_476_000);
        assert_eq!(
            format_time(retry, "+%Y-%m-%d %H:%M", Some("Asia/Tokyo")).unwrap(),
            "2026-10-20 15:00"
        );
        assert_eq!(limit(&[], screen, at), None);
        assert_eq!(
            limit(&cfg.limit_patterns["claude"], "unrelated weekly limit", at),
            None
        );
        assert_eq!(
            limit(
                &cfg.limit_patterns["claude"],
                "You've hit your weekly limit · resets unknown",
                at
            ),
            Some(None)
        );
        let dec = parse_time(
            "2026-12-31 23:00:00",
            "%Y-%m-%d %H:%M:%S",
            Some("Asia/Tokyo"),
        )
        .unwrap();
        assert_eq!(
            format_time(
                reset_time("Jan 1 at 12:30am (Asia/Tokyo)", dec).unwrap(),
                "+%Y-%m-%d %H:%M",
                Some("Asia/Tokyo")
            )
            .unwrap(),
            "2027-01-01 00:30"
        );
    }
    #[test]
    fn log_snapshot_is_bounded_and_lock_serializes_ticks() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path().join("state"), "tmux".into()).unwrap();
        let first = core.jobs_lock().unwrap().unwrap();
        assert!(core.jobs_lock().unwrap().is_none());
        // Parallel tests can fork and briefly inherit this descriptor.
        FileExt::unlock(&first).unwrap();
        drop(first);
        assert!(core.jobs_lock().unwrap().is_some());
        let log = dir.path().join("log");
        assert!(read_log(&log).unwrap().is_empty());
        fs::write(&log, vec![b'x'; 1024 * 1024 + 1]).unwrap();
        assert!(read_log(&log).is_err());
    }
}
