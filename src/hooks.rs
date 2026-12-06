//! The note habit, without context cost: Claude Code hooks that print at most one short line.
//! `pctl hooks run start` (SessionStart) points at the project's notes: how many, how new, and how
//! to recall and note. After a compaction it adds the last three results and decisions, so the
//! session comes back with the project's thread. `pctl hooks run prompt` (UserPromptSubmit) nudges,
//! at most once per 30 minutes, a session that worked a while without a note. Nothing outside a PCTL
//! session, no model calls, offline. `pctl hooks install` puts the two hooks into the harness's own
//! config, guarded so they do nothing outside a PCTL session.
use crate::{
    Core,
    action::{Acting, Actor},
    notes,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::{fs, path::Path, path::PathBuf, time::Duration};

/// What the hooks print, at most.
pub const START_BYTES: usize = 300;
pub const COMPACT_BYTES: usize = 600;
pub const NUDGE_BYTES: usize = 160;
/// A session is nudged when its last note (or its start) is this old and it used this many tools
/// since, at most once per `NUDGE_EVERY`.
const QUIET_SECS: u64 = 15 * 60;
const QUIET_TOOLS: usize = 20;
const NUDGE_EVERY: u64 = 30 * 60;

#[cfg(test)]
thread_local!(static BEFORE_PUBLISH: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) });

/// The session the hook runs in: its name, its run's start and its project's name and root.
struct Here {
    name: String,
    agent: String,
    started: u64,
    project: String,
    root: PathBuf,
    /// Launched read-only: pointed at recall, never asked to note.
    read_only: bool,
}

fn here(core: &Core) -> Option<Here> {
    Actor::from_env(core).require_session(core).ok()?;
    let agent = std::env::var("PCTL_AGENT_ID")
        .ok()
        .filter(|a| !a.is_empty())?;
    let r = core.registry().ok()?;
    let a = r.agents.iter().find(|a| a.id == agent)?;
    let p = r.projects.iter().find(|p| p.id == a.project_id)?;
    Some(Here {
        name: a.name.clone(),
        started: r
            .runs
            .iter()
            .find(|x| x.agent_id == agent)
            .map_or(0, |x| x.started_at),
        agent,
        project: p.name.clone(),
        root: PathBuf::from(&p.root),
        read_only: crate::session::read_only(&a.argv),
    })
}

/// The notes as lines, without the index lines of older ones.
fn note_lines(root: &Path) -> Vec<String> {
    notes::read_plain(root, &notes::file(root))
        .map(|r| r.0)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.starts_with("- "))
        .map(String::from)
        .collect()
}

fn age(secs: u64) -> String {
    match secs {
        s if s < 3600 => format!("{} min", (s / 60).max(1)),
        s if s < 2 * 86400 => format!("{} h", s / 3600),
        s => format!("{} d", s / 86400),
    }
}

/// At most `max` bytes of `s`, cut at a character, with `…` when cut.
fn cut(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.into();
    }
    let mut end = max.saturating_sub('…'.len_utf8());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// What the hook prints for `event` (`start`, `prompt`) given the hook's JSON on stdin; empty for
/// nothing. Never an error: a hook must not get in the session's way.
pub fn run(core: &Core, event: &str, input: &str) -> String {
    let Some(h) = here(core) else {
        return String::new();
    };
    let v: Value = serde_json::from_str(input).unwrap_or_default();
    match event {
        "start" => start(&h, v["source"] == "compact", crate::now()),
        "prompt" => nudge(core, &h, v["transcript_path"].as_str(), crate::now()),
        _ => String::new(),
    }
}

fn start(h: &Here, compact: bool, now: u64) -> String {
    let lines = note_lines(&h.root);
    let last = lines.iter().rev().find_map(|l| notes::when_of(l));
    let count = match last {
        Some(t) => format!(
            "{} lines (last {} ago)",
            lines.len(),
            age(now.saturating_sub(t))
        ),
        None => "none yet".into(),
    };
    // A session launched read-only is told where to look, not to write.
    let note = if h.read_only {
        ""
    } else {
        " · note: pctl note \"<line>\" --kind result|decision"
    };
    let pointer = cut(
        &format!(
            "pctl: {} notes {count} · recall: pctl recall <words>{note}",
            h.project
        ),
        START_BYTES,
    );
    if !compact {
        return pointer;
    }
    // After a compaction: the project's thread, the newest three results and decisions.
    let thread: Vec<&String> = lines
        .iter()
        .rev()
        .filter(|l| {
            l.get(19..)
                .is_some_and(|k| k.starts_with("result ") || k.starts_with("decision "))
        })
        .take(3)
        .collect();
    let mut out = pointer;
    let room = COMPACT_BYTES.saturating_sub(out.len() + 1);
    let each = room / thread.len().max(1);
    for l in thread.iter().rev() {
        out.push('\n');
        out.push_str(&cut(l.trim_start_matches("- "), each.saturating_sub(1)));
    }
    out
}

/// Seconds since the epoch of an ISO 8601 UTC time (`2026-10-23T05:12:33.123Z`).
fn utc_secs(s: &str) -> Option<u64> {
    let n = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let (y, m, d) = (n(0, 4)?, n(5, 7)?, n(8, 10)?);
    let (hh, mm, ss) = (n(11, 13)?, n(14, 16)?, n(17, 19)?);
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86400 + hh * 3600 + mm * 60 + ss).ok()
}

#[derive(Clone, Copy)]
enum HookAt {
    Root,
    Message,
    Content,
    Block,
    Stamp,
    Kind,
    Ignore,
}
#[derive(Default)]
struct HookValue {
    stamp: Option<u64>,
    tools: usize,
    tool: bool,
}
#[derive(serde::Deserialize)]
#[serde(field_identifier, rename_all = "lowercase")]
enum HookKey {
    Timestamp,
    Message,
    Content,
    Type,
    #[serde(other)]
    Other,
}
impl<'de> serde::de::DeserializeSeed<'de> for HookAt {
    type Value = HookValue;
    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        d: D,
    ) -> std::result::Result<HookValue, D::Error> {
        d.deserialize_any(self)
    }
}
impl<'de> serde::de::Visitor<'de> for HookAt {
    type Value = HookValue;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a transcript value")
    }
    fn visit_map<M: serde::de::MapAccess<'de>>(
        self,
        mut map: M,
    ) -> std::result::Result<HookValue, M::Error> {
        let mut value = HookValue::default();
        while let Some(key) = map.next_key::<HookKey>()? {
            match (self, key) {
                (Self::Root, HookKey::Timestamp) => {
                    value.stamp = map.next_value_seed(Self::Stamp)?.stamp
                }
                (Self::Root, HookKey::Message) => {
                    value.tools = map.next_value_seed(Self::Message)?.tools
                }
                (Self::Message, HookKey::Content) => {
                    value.tools = map.next_value_seed(Self::Content)?.tools
                }
                (Self::Block, HookKey::Type) => value.tool = map.next_value_seed(Self::Kind)?.tool,
                _ => {
                    map.next_value_seed(Self::Ignore)?;
                }
            }
        }
        Ok(value)
    }
    fn visit_seq<S: serde::de::SeqAccess<'de>>(
        self,
        mut seq: S,
    ) -> std::result::Result<HookValue, S::Error> {
        let mut value = HookValue::default();
        if matches!(self, Self::Content) {
            while let Some(block) = seq.next_element_seed(Self::Block)? {
                value.tools += usize::from(block.tool);
            }
        } else {
            while seq.next_element_seed(Self::Ignore)?.is_some() {}
        }
        Ok(value)
    }
    fn visit_str<E: serde::de::Error>(self, text: &str) -> std::result::Result<HookValue, E> {
        Ok(match self {
            Self::Stamp => HookValue {
                stamp: utc_secs(text),
                ..HookValue::default()
            },
            Self::Kind => HookValue {
                tool: text == "tool_use",
                ..HookValue::default()
            },
            _ => HookValue::default(),
        })
    }
    fn visit_bool<E: serde::de::Error>(self, _: bool) -> std::result::Result<HookValue, E> {
        Ok(HookValue::default())
    }
    fn visit_i64<E: serde::de::Error>(self, _: i64) -> std::result::Result<HookValue, E> {
        Ok(HookValue::default())
    }
    fn visit_u64<E: serde::de::Error>(self, _: u64) -> std::result::Result<HookValue, E> {
        Ok(HookValue::default())
    }
    fn visit_f64<E: serde::de::Error>(self, _: f64) -> std::result::Result<HookValue, E> {
        Ok(HookValue::default())
    }
    fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<HookValue, E> {
        Ok(HookValue::default())
    }
}

/// One logical line, including its already-read prefix. Only short keys/types and the timestamp
/// prefix affect the count: retain string prefixes, validating discarded tails as well. This also
/// bounds serde's scratch space for huge keys, timestamps and ignored outputs. Keep the original
/// literal prefilter (escaped type spellings alone did not count).
struct HookLine<'a, R> {
    prefix: std::io::Cursor<&'a [u8]>,
    input: &'a mut R,
    done: bool,
    literal: bool,
    matched: usize,
    utf8: u8,
    min: u8,
    max: u8,
    invalid: bool,
    string: bool,
    escape: bool,
    unicode: u8,
    code: u16,
    pair: u8,
    low: bool,
    invalid_json: bool,
    kept: usize,
    cut: bool,
}
impl<R: std::io::BufRead> std::io::Read for HookLine<'_, R> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        loop {
            let mut n = self.prefix.read(bytes)?;
            if n == 0 && !self.done {
                let chunk = self.input.fill_buf()?;
                let chunk = &chunk[..chunk.len().min(bytes.len())];
                let end = chunk.iter().position(|b| *b == b'\n');
                n = end.map_or(chunk.len(), |i| i + 1);
                bytes[..n].copy_from_slice(&chunk[..n]);
                self.done = n == 0 || end.is_some_and(|i| n > i);
                self.input.consume(n);
            }
            let mut shown = 0;
            let mut i = 0;
            while i < n {
                if self.cut
                    && self.string
                    && !self.escape
                    && self.unicode == 0
                    && self.pair == 0
                    && self.utf8 == 0
                    && (self.literal || self.matched == 0)
                {
                    // Discarded ASCII cannot alter string/UTF-8 state or begin the literal needle.
                    i += bytes[i..n]
                        .iter()
                        .position(|b| *b < 0x20 || *b >= 0x80 || matches!(*b, b'"' | b'\\'))
                        .unwrap_or(n - i);
                    if i == n {
                        break;
                    }
                }
                let b = bytes[i];
                i += 1;
                const NEEDLE: &[u8] = b"\"tool_use\"";
                if !self.literal {
                    self.matched = if b == NEEDLE[self.matched] {
                        self.matched + 1
                    } else {
                        usize::from(b == b'"')
                    };
                    self.literal = self.matched == NEEDLE.len();
                }
                let boundary =
                    !self.escape && self.unicode == 0 && self.pair == 0 && self.utf8 == 0;
                let closing = self.string && !self.escape && self.unicode == 0 && b == b'"';
                let keep = if !self.string || closing {
                    true
                } else {
                    if self.kept >= 256 * 1024 && boundary {
                        self.cut = true;
                    }
                    if !self.cut {
                        self.kept += 1;
                    }
                    !self.cut
                };
                if keep {
                    bytes[shown] = b;
                    shown += 1;
                }
                if self.string {
                    self.invalid_json |= b < 0x20;
                    if self.pair > 0 {
                        let expected = if self.pair == 1 { b'\\' } else { b'u' };
                        self.invalid_json |= b != expected;
                        if self.pair == 2 {
                            self.low = true;
                            self.pair = 0;
                        } else {
                            self.pair = 2;
                        }
                    }
                    if self.unicode > 0 {
                        let digit = match b {
                            b'0'..=b'9' => b - b'0',
                            b'a'..=b'f' => b - b'a' + 10,
                            b'A'..=b'F' => b - b'A' + 10,
                            _ => {
                                self.invalid_json = true;
                                0
                            }
                        };
                        self.code = (self.code << 4) | u16::from(digit);
                        self.unicode -= 1;
                        if self.unicode == 0 {
                            if self.low {
                                self.invalid_json |= !(0xdc00..=0xdfff).contains(&self.code);
                                self.low = false;
                            } else if (0xd800..=0xdbff).contains(&self.code) {
                                self.pair = 1;
                            } else {
                                self.invalid_json |= (0xdc00..=0xdfff).contains(&self.code);
                            }
                        }
                    } else if self.escape {
                        self.escape = false;
                        if b == b'u' {
                            self.unicode = 4;
                            self.code = 0;
                        } else if !matches!(
                            b,
                            b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't'
                        ) {
                            self.invalid_json = true;
                        }
                    } else if b == b'\\' {
                        self.escape = true;
                    } else if b == b'"' {
                        self.string = false;
                    }
                } else if b == b'"' {
                    self.string = true;
                    self.kept = 0;
                    self.cut = false;
                }
                if self.utf8 > 0 {
                    self.invalid |= b < self.min || b > self.max;
                    self.utf8 -= 1;
                    (self.min, self.max) = (0x80, 0xbf);
                } else {
                    let (left, min, max) = match b {
                        0..=0x7f => (0, 0x80, 0xbf),
                        0xc2..=0xdf => (1, 0x80, 0xbf),
                        0xe0 => (2, 0xa0, 0xbf),
                        0xed => (2, 0x80, 0x9f),
                        0xe1..=0xec | 0xee..=0xef => (2, 0x80, 0xbf),
                        0xf0 => (3, 0x90, 0xbf),
                        0xf4 => (3, 0x80, 0x8f),
                        0xf1..=0xf3 => (3, 0x80, 0xbf),
                        _ => {
                            self.invalid = true;
                            (0, 0x80, 0xbf)
                        }
                    };
                    (self.utf8, self.min, self.max) = (left, min, max);
                }
            }
            if shown > 0 || n == 0 {
                return Ok(shown);
            }
        }
    }
}

/// Tool uses in the transcript (one JSON object per line) at or after `since`.
fn tool_uses(transcript: &Path, since: u64) -> usize {
    use serde::de::DeserializeSeed;
    use std::io::{BufRead, Read};
    let Ok(file) = fs::File::open(transcript) else {
        return 0;
    };
    let mut input = std::io::BufReader::with_capacity(1024 * 1024, file);
    let mut prefix = Vec::new();
    let mut count = 0;
    loop {
        prefix.clear();
        let Ok(n) = input
            .by_ref()
            .take(256 * 1024)
            .read_until(b'\n', &mut prefix)
        else {
            return 0;
        };
        if n == 0 {
            return count;
        }
        if prefix.last() == Some(&b'\n') || n < 256 * 1024 {
            let Ok(text) = std::str::from_utf8(&prefix) else {
                return 0;
            };
            if text.contains("\"tool_use\"")
                && let Ok(v) = serde_json::from_str::<Value>(text)
                && v["timestamp"]
                    .as_str()
                    .and_then(utc_secs)
                    .is_some_and(|t| t >= since)
            {
                count += v["message"]["content"]
                    .as_array()
                    .map_or(0, |c| c.iter().filter(|b| b["type"] == "tool_use").count());
            }
            continue;
        }
        // Unusually large records use a selective visitor: tool outputs/images are validated and
        // discarded as they arrive, rather than becoming a line or a JSON String on the heap.
        let mut line = std::io::BufReader::new(HookLine {
            prefix: std::io::Cursor::new(&prefix),
            input: &mut input,
            done: false,
            literal: false,
            matched: 0,
            utf8: 0,
            min: 0x80,
            max: 0xbf,
            invalid: false,
            string: false,
            escape: false,
            unicode: 0,
            code: 0,
            pair: 0,
            low: false,
            invalid_json: false,
            kept: 0,
            cut: false,
        });
        let result = {
            let mut de = serde_json::Deserializer::from_reader(&mut line);
            HookAt::Root
                .deserialize(&mut de)
                .and_then(|v| de.end().map(|_| v))
        };
        if std::io::copy(&mut line, &mut std::io::sink()).is_err() {
            return 0;
        }
        let line = line.into_inner();
        if line.invalid || line.utf8 != 0 {
            return 0;
        }
        if line.literal
            && !line.invalid_json
            && let Ok(v) = result
            && v.stamp.is_some_and(|t| t >= since)
        {
            count += v.tools;
        }
    }
}

fn nudge(core: &Core, h: &Here, transcript: Option<&str>, now: u64) -> String {
    if h.read_only {
        return String::new();
    }
    let mine = format!("[by {}]", h.name);
    let since = note_lines(&h.root)
        .iter()
        .rev()
        .filter(|l| l.ends_with(&mine))
        .find_map(|l| notes::when_of(l))
        .unwrap_or(h.started)
        .max(h.started);
    if since == 0 || now.saturating_sub(since) < QUIET_SECS {
        return String::new();
    }
    let mark = core.state.join("hooks").join(format!("{}.json", h.agent));
    let nudged = fs::read(&mark)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v["nudged_at"].as_u64())
        .unwrap_or(0);
    if now.saturating_sub(nudged) < NUDGE_EVERY {
        return String::new();
    }
    let used = transcript.map_or(0, |t| tool_uses(Path::new(t), since));
    if used < QUIET_TOOLS {
        return String::new();
    }
    if fs::create_dir_all(mark.parent().expect("a folder")).is_ok() {
        let _ = fs::write(&mark, json!({"nudged_at": now}).to_string());
    }
    cut(
        &format!(
            "pctl: {} min and {used} tool calls since your last note · pctl note \"<what you found or decided>\" --kind result",
            now.saturating_sub(since) / 60
        ),
        NUDGE_BYTES,
    )
}

/// The two hooks as they go into the harness's config: they run only inside a PCTL session.
fn command(event: &str) -> String {
    format!(
        "[ -n \"${{PCTL_AGENT_ID:-}}\" ] && [ -x \"${{PCTL_BIN:-}}\" ] && \"$PCTL_BIN\" hooks run {event}; exit 0"
    )
}
fn ours(group: &Value) -> bool {
    group["hooks"].as_array().into_iter().flatten().any(|h| {
        h["command"]
            .as_str()
            .is_some_and(|c| c.contains("hooks run "))
    })
}

/// Claude Code's user settings: `$CLAUDE_CONFIG_DIR/settings.json`, else `~/.claude/settings.json`.
pub fn settings_path() -> Result<PathBuf> {
    let dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude")))
        .context("neither CLAUDE_CONFIG_DIR nor HOME is set")?;
    Ok(dir.join("settings.json"))
}

/// Install or remove hooks; the answer and audit line name the caller.
pub fn install_by(core: &Core, actor: &Actor, remove: bool, dry_run: bool) -> Result<Value> {
    actor.require_session(core)?;
    let admin = actor.admin(core);
    let _acting = Acting::set(actor);
    let mut out = install(&settings_path()?, remove, dry_run)?;
    out["actor"] = actor.label().into();
    if let Some(name) = admin {
        out["session"] = name.into();
    }
    if out["changed"] == true && !dry_run {
        let what = if remove {
            "hooks remove"
        } else {
            "hooks install"
        };
        let _ = core.audit(what, "", &out["file"].to_string());
    }
    Ok(out)
}

fn settings_target(path: &Path) -> Result<PathBuf> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let path =
        fs::canonicalize(parent)?.join(path.file_name().context("settings file has no name")?);
    match fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_symlink() => fs::canonicalize(&path).with_context(|| {
            format!(
                "{} is a symbolic link to a file that is not there; nothing changed",
                path.display()
            )
        }),
        Ok(_) => Ok(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(path),
        Err(e) => Err(e.into()),
    }
}

fn settings_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Put the two hooks into the harness's config (or take them out): every other hook and key stays,
/// a second install changes nothing, and the file before the change is kept beside it.
pub fn install(path: &Path, remove: bool, dry_run: bool) -> Result<Value> {
    let target = if dry_run {
        path.to_path_buf()
    } else {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        settings_target(path)?
    };
    let _lock = if dry_run {
        None
    } else {
        let name = target
            .file_name()
            .context("settings file has no name")?
            .to_string_lossy();
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(target.with_file_name(format!(".{name}.pctl-lock")))?;
        ensure!(
            crate::lock_within(&lock, Duration::from_secs(5))?,
            "settings lock timeout"
        );
        ensure!(
            settings_target(path)? == target,
            "settings target changed; retry installation"
        );
        Some(lock)
    };
    let before_bytes = settings_bytes(&target)?;
    let before = match &before_bytes {
        Some(bytes) => serde_json::from_slice::<Value>(bytes)
            .with_context(|| format!("{} is not JSON; nothing changed", path.display()))?,
        None => json!({}),
    };
    ensure!(
        before.is_object(),
        "{} is not a JSON object; nothing changed",
        path.display()
    );
    let mut after = before.clone();
    let mut added = vec![];
    let mut removed = vec![];
    for (event, name, matcher) in [
        (
            "SessionStart",
            "start",
            Some("^(startup|resume|clear|compact)$"),
        ),
        ("UserPromptSubmit", "prompt", None),
    ] {
        let list = after["hooks"][event]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let (mine, others): (Vec<Value>, Vec<Value>) = list.into_iter().partition(ours);
        let mut list = others;
        if remove {
            if !mine.is_empty() {
                removed.push(event);
            }
        } else if mine.is_empty() {
            let mut group =
                json!({"hooks": [{"type": "command", "command": command(name), "timeout": 10}]});
            if let Some(m) = matcher {
                group["matcher"] = json!(m);
            }
            list.push(group);
            added.push(event);
        } else {
            list.extend(mine);
        }
        if list.is_empty() {
            if let Some(h) = after["hooks"].as_object_mut() {
                h.remove(event);
            }
        } else {
            after["hooks"][event] = json!(list);
        }
    }
    if after["hooks"]
        .as_object()
        .is_some_and(serde_json::Map::is_empty)
    {
        after.as_object_mut().expect("an object").remove("hooks");
    }
    let changed = after != before;
    if changed && !dry_run {
        #[cfg(test)]
        if let Some(callback) = BEFORE_PUBLISH.with(|hook| hook.borrow_mut().take()) {
            callback();
        }
        ensure!(
            settings_target(path)? == target && settings_bytes(&target)? == before_bytes,
            "settings changed during installation; retry"
        );
        if let Some(bytes) = &before_bytes {
            let mode = fs::metadata(&target)?.permissions().mode() & 0o7777;
            let original = path.with_extension("json.pctl-original");
            crate::atomic::create_once(&original, bytes, mode)?;
            crate::atomic::write(
                &path.with_extension("json.pctl-backup"),
                bytes,
                mode,
                crate::atomic::Flush::No,
            )?;
        }
        let text = serde_json::to_string_pretty(&after)? + "\n";
        // shortcut: external editors can race after this check, use cooperative locking for atomic conflict rejection.
        // The new file has the old one's mode: settings may hold tokens and may be 0600.
        crate::atomic::replace(&target, text.as_bytes(), crate::atomic::Flush::No, || {
            if settings_target(path).map_err(std::io::Error::other)? != target
                || settings_bytes(&target).map_err(std::io::Error::other)? != before_bytes
            {
                return Err(std::io::Error::other(
                    "settings changed during installation; retry",
                ));
            }
            Ok(())
        })?;
    }
    Ok(
        json!({"file": path, "added": added, "removed": removed, "changed": changed, "dry_run": dry_run}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn oversized_ignored_values_keep_json_validation_and_bound_strings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let padding = "x".repeat(300 * 1024);
        let base = format!(
            "{{\"timestamp\":\"2026-10-03T00:00:00Z\",\"message\":{{\"content\":[{{\"type\":\"tool_use\"}}]}},\"padding\":\"{padding}"
        );
        for tail in [
            r#"\uD83D\uDE00"}"#,
            r#"\uD800"}"#,
            r#"\uDC00"}"#,
            r#"\uD800\uD800"}"#,
            r#"\\uD800"}"#,
            r#"","number":1e999}"#,
            r#"\q"}"#,
            r#"\""}"#,
            "\t\"}",
            "\0\"}",
        ] {
            let text = base.clone() + tail;
            let golden = usize::from(serde_json::from_str::<Value>(&text).is_ok());
            fs::write(&path, &text).unwrap();
            assert_eq!(tool_uses(&path, 0), golden, "{tail}");
        }
        for depth in [120, 126, 127, 128, 130] {
            let text = format!(
                "{base}\",\"nested\":{}0{}}}",
                "[".repeat(depth),
                "]".repeat(depth)
            );
            let golden = usize::from(serde_json::from_str::<Value>(&text).is_ok());
            fs::write(&path, &text).unwrap();
            assert_eq!(tool_uses(&path, 0), golden, "depth {depth}");
        }
        // A giant timestamp preserves the prefix read by utc_secs; a giant key cannot become a known key.
        let text = format!(
            "{{\"timestamp\":\"2026-10-03T00:00:00Z{padding}\",\"{padding}\":\"{padding}\",\"message\":{{\"content\":[{{\"type\":\"tool_use\"}}]}}}}"
        );
        fs::write(&path, text).unwrap();
        assert_eq!(tool_uses(&path, 0), 1);
        for codepoint in ["한", "😀", r#"\uD83D\uDE00"#] {
            let text = format!(
                "{{\"timestamp\":\"2026-10-03T00:00:00Z\",\"padding\":\"{}{codepoint}{padding}\",\"message\":{{\"content\":[{{\"type\":\"tool_use\"}}]}}}}",
                "x".repeat(256 * 1024 - 1)
            );
            fs::write(&path, text).unwrap();
            assert_eq!(tool_uses(&path, 0), 1);
        }
    }

    #[test]
    fn oversized_hook_records_preserve_shapes_duplicates_literals_and_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let padding = "x".repeat(300 * 1024);
        let messages = [
            r#"{"content":[null,true,4,"tool_use",{"type":"tool_use"},{"type":false},{"type":"tool_use","type":"text"},{"type":"text","type":"tool_use"}]}"#,
            r#"{"content":[{"type":"\u0074ool_use"}]}"#,
            r#"{"content":[{"type":"text","text":"\"tool_use\""},{"type":"\u0074ool_use"}]}"#,
            r#"{"content":[{"type":"tool_use"}],"content":"tool_use"}"#,
            r#"{"content":[{"type":"tool_use"}]}"#,
        ];
        let since = utc_secs("2026-10-02T00:00:00Z").unwrap();
        for message in messages {
            let text = format!(
                "{{\"timestamp\":\"2026-10-03T00:00:00Z\",\"padding\":\"{padding}\",\"message\":{message}}}"
            );
            let v: Value = serde_json::from_str(&text).unwrap();
            let expected = if text.contains("\"tool_use\"") {
                v["message"]["content"]
                    .as_array()
                    .map_or(0, |c| c.iter().filter(|b| b["type"] == "tool_use").count())
            } else {
                0
            };
            for suffix in ["", "\n"] {
                fs::write(&path, text.clone() + suffix).unwrap();
                assert_eq!(tool_uses(&path, since), expected, "{message}");
            }
        }
        // A split code point is valid; invalid bytes in an ignored output still invalidate the file.
        let prefix = format!(
            "{{\"timestamp\":\"2026-10-03T00:00:00Z\",\"message\":{{\"content\":[{{\"type\":\"tool_use\"}},{{\"type\":\"tool_result\",\"content\":\"{padding}"
        );
        let mut bytes = prefix.into_bytes();
        bytes.extend_from_slice("한글".as_bytes());
        bytes.extend_from_slice(b"\"}]}}\n");
        fs::write(&path, &bytes).unwrap();
        assert_eq!(tool_uses(&path, since), 1);
        bytes[300 * 1024] = 0xff;
        fs::write(&path, bytes).unwrap();
        assert_eq!(tool_uses(&path, since), 0);
    }

    #[test]
    fn streamed_tool_counts_match_the_whole_file_for_claude_and_codex() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let rows = [
            json!({"timestamp":"2026-10-01T00:00:00Z","message":{"content":[{"type":"tool_use"}]}}),
            json!({"timestamp":"2026-10-02T00:00:00Z","message":{"content":[{"type":"tool_use"},{"type":"text","text":"한글"},{"type":"tool_use"}]}}),
            json!({"timestamp":"2026-10-03T00:00:00Z","message":{"content":[{"type":"tool_result","content":"x".repeat(2*1024*1024)}]}}),
            json!({"timestamp":"2026-10-04T00:00:00Z","type":"response_item","payload":{"type":"function_call","name":"exec","arguments":"{}"}}),
            json!({"timestamp":"2026-10-05T00:00:00Z","message":{"content":[{"type":"tool_use"}]}}),
        ];
        let text = rows
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\ninvalid JSON\n";
        for text in [text.clone(), text.trim_end().to_string()] {
            fs::write(&path, &text).unwrap();
            for since in [0, utc_secs("2026-10-02T00:00:00Z").unwrap(), u64::MAX] {
                let golden: usize = text
                    .lines()
                    .filter(|l| l.contains("\"tool_use\""))
                    .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                    .filter(|v| {
                        v["timestamp"]
                            .as_str()
                            .and_then(utc_secs)
                            .is_some_and(|t| t >= since)
                    })
                    .map(|v| {
                        v["message"]["content"]
                            .as_array()
                            .map_or(0, |c| c.iter().filter(|b| b["type"] == "tool_use").count())
                    })
                    .sum();
                assert_eq!(tool_uses(&path, since), golden);
            }
        }
        fs::write(&path, b"\xff").unwrap();
        assert_eq!(tool_uses(&path, 0), 0);
    }

    #[test]
    fn install_refuses_settings_edited_or_created_after_its_snapshot() {
        for existed in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let path = d.path().join("settings.json");
            if existed {
                fs::write(&path, "{}").unwrap();
            }
            let edited = path.clone();
            BEFORE_PUBLISH.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    fs::write(edited, "{\"editor\":true}").unwrap();
                }))
            });
            let result = install(&path, false, false);
            assert!(
                result.is_err(),
                "overwrote settings edited during installation"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), "{\"editor\":true}");
            assert!(!path.with_extension("json.pctl-original").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn install_refuses_a_settings_link_retargeted_after_its_snapshot() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let old = d.path().join("old.json");
        let new = d.path().join("new.json");
        let link = d.path().join("settings.json");
        fs::write(&old, "{}").unwrap();
        fs::write(&new, "{\"editor\":true}").unwrap();
        symlink(&old, &link).unwrap();
        let changed = link.clone();
        let target = new.clone();
        BEFORE_PUBLISH.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                fs::remove_file(&changed).unwrap();
                symlink(target, changed).unwrap();
            }))
        });
        assert!(install(&link, false, false).is_err());
        assert_eq!(fs::read_to_string(old).unwrap(), "{}");
        assert_eq!(fs::read_to_string(new).unwrap(), "{\"editor\":true}");
    }

    #[test]
    fn an_iso_time_is_read_as_utc_seconds() {
        assert_eq!(utc_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(utc_secs("2026-10-23T05:12:33.123Z"), Some(1_792_732_353));
        assert_eq!(utc_secs("2000-02-29T12:00:00Z"), Some(951_825_600));
        assert_eq!(utc_secs("nonsense"), None);
    }
    #[test]
    fn install_adds_ours_once_keeps_every_other_hook_and_remove_takes_only_ours() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("settings.json");
        let theirs = json!({"model": "x", "hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": "other"}]}],
            "Stop": [{"hooks": [{"type": "command", "command": "stop"}]}]}});
        fs::write(&path, theirs.to_string()).unwrap();
        let r = install(&path, false, true).unwrap();
        assert_eq!(
            (r["changed"].clone(), r["dry_run"].clone()),
            (json!(true), json!(true))
        );
        assert_eq!(
            serde_json::from_str::<Value>(&fs::read_to_string(&path).unwrap()).unwrap(),
            theirs,
            "a dry run writes nothing"
        );
        let r = install(&path, false, false).unwrap();
        assert_eq!(r["added"], json!(["SessionStart", "UserPromptSubmit"]));
        let v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["model"], "x");
        assert_eq!(v["hooks"]["SessionStart"].as_array().unwrap().len(), 2);
        assert_eq!(v["hooks"]["Stop"], theirs["hooks"]["Stop"]);
        assert!(
            v["hooks"]["SessionStart"][1]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .contains("[ -n \"${PCTL_AGENT_ID:-}\" ]")
        );
        assert_eq!(
            serde_json::from_str::<Value>(
                &fs::read_to_string(path.with_extension("json.pctl-backup")).unwrap()
            )
            .unwrap(),
            theirs
        );
        assert_eq!(
            install(&path, false, false).unwrap()["changed"],
            false,
            "once"
        );
        let r = install(&path, true, false).unwrap();
        assert_eq!(r["removed"], json!(["SessionStart", "UserPromptSubmit"]));
        assert_eq!(
            serde_json::from_str::<Value>(&fs::read_to_string(&path).unwrap()).unwrap(),
            theirs
        );
        // The backup is the file before the last change; the original stays what the person had.
        let read = |ext: &str| -> Value {
            serde_json::from_str(&fs::read_to_string(path.with_extension(ext)).unwrap()).unwrap()
        };
        assert_ne!(read("json.pctl-backup"), theirs);
        assert_eq!(read("json.pctl-original"), theirs);
        fs::write(&path, "{not json").unwrap();
        assert!(
            install(&path, false, false).is_err(),
            "a broken file is left alone"
        );
    }
    #[cfg(unix)]
    #[test]
    fn the_settings_file_keeps_its_mode_and_a_link_to_it_is_followed() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("settings.json");
        fs::write(&path, "{\"model\": \"x\"}").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        install(&path, false, false).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600, "a private file stays private");
        install(&path, true, false).unwrap();
        assert_eq!(mode(&path), 0o600, "also when the hooks are taken out");
        // the file is a link into a dotfiles folder: the target changes, the link stays
        let dots = tempfile::tempdir().unwrap();
        let real = dots.path().join("claude-settings.json");
        fs::write(&real, "{\"model\": \"y\"}").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
        let link = d.path().join("linked.json");
        symlink(&real, &link).unwrap();
        install(&link, false, false).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link is still a link"
        );
        let v: Value = serde_json::from_str(&fs::read_to_string(&real).unwrap()).unwrap();
        assert_eq!(
            (v["model"].as_str(), v["hooks"]["SessionStart"].is_array()),
            (Some("y"), true)
        );
        assert_eq!(mode(&real), 0o640, "the target keeps its mode");
        let leftovers: Vec<_> = fs::read_dir(dots.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(
            leftovers
                .iter()
                .filter(|name| *name != ".claude-settings.json.pctl-lock")
                .count(),
            1,
            "no temp file is left in the target's folder: {leftovers:?}"
        );
        // a leftover temp name that is a link to another file is replaced, never written through
        let victim = dots.path().join("victim.txt");
        fs::write(&victim, "keep me").unwrap();
        let plain = d.path().join("plain.json");
        fs::write(&plain, "{}").unwrap();
        symlink(&victim, plain.with_extension("json.pctl-tmp")).unwrap();
        install(&plain, false, false).unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep me");
        assert!(fs::read_to_string(&plain).unwrap().contains("SessionStart"));
        // a link to nothing is said, not replaced
        let dangling = d.path().join("dangling.json");
        symlink(d.path().join("nowhere").join("s.json"), &dangling).unwrap();
        let e = install(&dangling, false, false).unwrap_err().to_string();
        assert!(
            e.contains("symbolic link")
                && fs::symlink_metadata(&dangling)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
            "{e}"
        );
    }

    #[test]
    fn a_read_only_session_is_pointed_at_recall_only_and_is_never_nudged_to_note() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("AGENTS.docs")).unwrap();
        fs::write(
            notes::file(d.path()),
            "- 2026-10-20 10:00 result earlier finding [by w9]\n",
        )
        .unwrap();
        let h = Here {
            name: "rev".into(),
            agent: "a".into(),
            started: 1,
            project: "demo".into(),
            root: d.path().into(),
            read_only: true,
        };
        let p = start(&h, false, 1_800_000_000);
        assert!(
            p.contains("recall: pctl recall") && !p.contains("pctl note"),
            "{p}"
        );
        let c = start(&h, true, 1_800_000_000);
        assert!(
            c.contains("earlier finding"),
            "what is already known still comes back: {c}"
        );
        let core = Core::new(d.path().join("state"), "tmux".into()).unwrap();
        assert_eq!(
            nudge(&core, &h, None, 1_900_000_000),
            "",
            "no nudge to write"
        );
        let writable = Here {
            read_only: false,
            ..h
        };
        assert!(start(&writable, false, 1_800_000_000).contains("pctl note"));
    }

    #[test]
    fn the_pointer_fits_and_after_compaction_brings_the_last_results_and_decisions() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("AGENTS.docs")).unwrap();
        let long = "x".repeat(400);
        let lines: Vec<String> = (0..10)
            .map(|i| {
                format!(
                    "- 2026-10-2{} 10:00 {} step {i} {long} [by w1]",
                    i % 3,
                    ["result", "fact", "decision"][i % 3]
                )
            })
            .collect();
        fs::write(notes::file(d.path()), lines.join("\n") + "\n").unwrap();
        let h = Here {
            name: "w1".into(),
            agent: "a".into(),
            started: 0,
            project: "demo".into(),
            root: d.path().into(),
            read_only: false,
        };
        let p = start(&h, false, 1_800_000_000);
        assert!(
            p.starts_with("pctl: demo notes 10 lines (last ") && p.len() <= START_BYTES,
            "{p}"
        );
        let c = start(&h, true, 1_800_000_000);
        assert!(c.len() <= COMPACT_BYTES, "{}", c.len());
        assert_eq!(c.lines().count(), 4);
        assert!(
            c.lines().nth(3).unwrap().contains("step 9") && !c.contains("fact step"),
            "{c}"
        );
        let none = Here {
            root: d.path().join("nowhere"),
            ..h
        };
        assert!(start(&none, false, 1).contains("notes none yet"));
    }
}
