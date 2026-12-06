//! Read only transcripts selected by registered or closed conversation identities.
use super::{Hit, MAX_LIMIT, Source, matches, rank, snippet};
use crate::{Project, Registry};
use serde_json::Value;
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_LINE: usize = 1024 * 1024;
const MAX_ENTRIES: usize = 50_000;
#[derive(Clone)]
struct Session {
    name: String,
    harness: String,
    conversation: String,
    cwd: String,
}
struct Search<'a> {
    until: Instant,
    cutoff: SystemTime,
    words: &'a [String],
    tools: bool,
    hits: Vec<Hit>,
    notes: HashSet<&'static str>,
    entries: usize,
}
impl Search<'_> {
    fn ready(&mut self) -> bool {
        if Instant::now() >= self.until {
            self.notes
                .insert("transcript search partial: time budget exhausted");
            false
        } else {
            true
        }
    }
    fn emit(
        &mut self,
        s: &Session,
        path: &Path,
        line: usize,
        role: &str,
        when: Option<u64>,
        text: &str,
    ) {
        if let Some(at) = matches(text, self.words) {
            self.hits.push(Hit {
                source: Source::Transcript,
                path: path.to_string_lossy().into_owned(),
                line: Some(line),
                when,
                session: Some(s.name.clone()),
                conversation: Some(s.conversation.clone()),
                role: Some(role.into()),
                snippet: snippet(text, at),
            });
            if self.hits.len() > MAX_LIMIT * 2 {
                self.hits = rank(std::mem::take(&mut self.hits), MAX_LIMIT);
            }
        }
    }
    fn file(&mut self, path: &Path, recent: bool) -> Option<File> {
        if !self.ready() {
            return None;
        }
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        let m = f.metadata().ok()?;
        if !m.is_file() || (recent && m.modified().ok()? < self.cutoff) {
            return None;
        }
        Some(f)
    }
    fn jsonl(
        &mut self,
        path: &Path,
        recent: bool,
        mut consume: impl FnMut(&mut Self, usize, Value),
    ) {
        let Some(f) = self.file(path, recent) else {
            return;
        };
        let Ok(reader) = crate::rollout::reader(path, f) else {
            self.notes
                .insert("transcript search partial: a file could not be read");
            return;
        };
        let mut input = BufReader::new(reader);
        let (mut line, mut number, mut oversized) = (Vec::new(), 1, false);
        while self.ready() {
            let Ok(chunk) = input.fill_buf() else {
                self.notes
                    .insert("transcript search partial: a file could not be read");
                break;
            };
            if chunk.is_empty() {
                if !line.is_empty()
                    && !oversized
                    && let Ok(v) = serde_json::from_slice(&line)
                {
                    consume(self, number, v);
                }
                break;
            }
            let end = chunk.iter().position(|b| *b == b'\n').map(|i| i + 1);
            let n = end.unwrap_or(chunk.len());
            let body = n - usize::from(end.is_some());
            if !oversized && line.len().saturating_add(body) <= MAX_LINE {
                line.extend_from_slice(&chunk[..body]);
            } else {
                oversized = true;
                line.clear();
                self.notes
                    .insert("transcript search partial: oversized lines skipped");
            }
            input.consume(n);
            if end.is_some() {
                if !oversized
                    && line.len() <= MAX_LINE
                    && let Ok(v) = serde_json::from_slice(&line)
                {
                    consume(self, number, v);
                }
                line.clear();
                oversized = false;
                number += 1;
            }
        }
    }
    fn record(&mut self, path: &Path, recent: bool) -> Option<Value> {
        let mut file = self.file(path, recent)?;
        let (mut bytes, mut buffer) = (Vec::new(), [0; 8192]);
        while self.ready() {
            let n = match file.read(&mut buffer) {
                Ok(0) => return serde_json::from_slice(&bytes).ok(),
                Ok(n) => n,
                Err(_) => {
                    self.notes
                        .insert("transcript search partial: a file could not be read");
                    return None;
                }
            };
            if bytes.len().saturating_add(n) > MAX_LINE {
                self.notes
                    .insert("transcript search partial: oversized lines skipped");
                return None;
            }
            bytes.extend_from_slice(&buffer[..n]);
        }
        None
    }
    fn walk(&mut self, root: &Path, mut found: impl FnMut(&mut Self, &Path)) {
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            if !self.ready() {
                break;
            }
            let Ok(rd) = fs::read_dir(dir) else {
                continue;
            };
            for entry in rd {
                if !self.ready() {
                    return;
                }
                self.entries += 1;
                if self.entries > MAX_ENTRIES {
                    self.notes
                        .insert("transcript search partial: file discovery limit reached");
                    return;
                }
                let Ok(e) = entry else {
                    continue;
                };
                let Ok(t) = e.file_type() else {
                    continue;
                };
                if t.is_dir() {
                    stack.push(e.path());
                } else if t.is_file() {
                    found(self, &e.path());
                }
            }
        }
    }
    fn message(&mut self, s: &Session, path: &Path, line: usize, v: Value) {
        let when = timestamp(&v["timestamp"]);
        if s.harness == "claude" {
            if v.get("sessionId")
                .and_then(Value::as_str)
                .is_some_and(|id| id != s.conversation)
            {
                return;
            }
            let msg = &v["message"];
            let role = msg["role"].as_str().unwrap_or("");
            if !matches!(role, "user" | "assistant") {
                return;
            }
            if let Some(text) = msg["content"].as_str() {
                self.emit(s, path, line, role, when, text);
            }
            if let Some(blocks) = msg["content"].as_array() {
                let text = blocks
                    .iter()
                    .filter(|b| b["type"] == "text")
                    .filter_map(|b| b["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                self.emit(s, path, line, role, when, &text);
                if self.tools {
                    for b in blocks.iter().filter(|b| b["type"] == "tool_result") {
                        let text = content_text(&b["content"]);
                        self.emit(s, path, line, "tool", when, &text);
                    }
                }
            }
        } else if v["type"] == "response_item" {
            let p = &v["payload"];
            if p["type"] == "message" {
                let role = p["role"].as_str().unwrap_or("");
                if matches!(role, "user" | "assistant") {
                    self.emit(s, path, line, role, when, &content_text(&p["content"]));
                }
            } else if self.tools
                && matches!(
                    p["type"].as_str(),
                    Some("function_call_output" | "custom_tool_call_output")
                )
            {
                self.emit(s, path, line, "tool", when, &content_text(&p["output"]));
            }
        }
    }
    fn opencode_part(
        &mut self,
        s: &Session,
        path: &Path,
        line: usize,
        role: &str,
        when: Option<u64>,
        part: &Value,
    ) {
        if part["type"] == "oversized" {
            self.notes
                .insert("transcript search partial: oversized lines skipped");
            return;
        }
        if part["type"] == "text" && matches!(role, "user" | "assistant") {
            if let Some(text) = part["text"].as_str() {
                self.emit(s, path, line, role, when, text);
            }
        } else if self.tools
            && part["type"] == "tool"
            && let Some(text) = part["state"]["output"]
                .as_str()
                .or_else(|| part["state"]["error"].as_str())
        {
            self.emit(s, path, line, "tool", when, text);
        }
    }
    fn sqlite(&mut self, s: &Session, db: &Path) {
        if self.file(db, false).is_none() {
            self.notes
                .insert("transcript search partial: OpenCode read-only open failed");
            return;
        }
        let secs = self
            .cutoff
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        // IDs are validated before interpolation; no user config, extensions, writes or network.
        let query = format!(
            "SELECT json_object('row',p.rowid,'role',json_extract(m.data,'$.role'),'time',m.time_created,'part',json(CASE WHEN length(CAST(p.data AS BLOB)) > {} THEN '{{\"type\":\"oversized\"}}' WHEN json_valid(p.data) THEN p.data ELSE '{{\"type\":\"invalid\"}}' END)) FROM part p JOIN message m ON m.id=p.message_id AND m.session_id=p.session_id JOIN session s ON s.id=p.session_id WHERE s.id='{}' AND s.time_updated/1000 >= {} AND json_valid(m.data);",
            MAX_LINE, s.conversation, secs
        );
        let child = crate::child_command("sqlite3")
            .args([
                "-batch",
                "-readonly",
                "-init",
                "/dev/null",
                "-cmd",
                ".timeout 100",
                "-cmd",
                ".limit length 67108864",
            ])
            .arg(db)
            .arg(query)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .spawn();
        let Ok(mut child) = child else {
            self.notes
                .insert("transcript search partial: OpenCode SQLite requires sqlite3 on PATH");
            return;
        };
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return;
        };
        use std::os::fd::AsRawFd;
        let fd = stdout.as_raw_fd();
        // Nonblocking reads bound EOF waits too, including an inherited pipe held by a descendant.
        if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        let (mut buf, mut row, mut oversized, mut eof, mut failed) =
            ([0; 65536], Vec::new(), false, false, false);
        while self.ready() {
            match stdout.read(&mut buf) {
                Ok(0) => eof = true,
                Ok(n) => {
                    for b in &buf[..n] {
                        if *b == b'\n' {
                            if !oversized
                                && let Ok(v) = serde_json::from_slice::<Value>(&row)
                                && let Some(line) = v["row"]
                                    .as_u64()
                                    .and_then(|n| usize::try_from(n).ok())
                                    .filter(|n| *n > 0)
                            {
                                self.opencode_part(
                                    s,
                                    db,
                                    line,
                                    v["role"].as_str().unwrap_or(""),
                                    v["time"].as_u64().map(|t| t / 1000),
                                    &v["part"],
                                );
                            }
                            row.clear();
                            oversized = false;
                        } else if !oversized && row.len() < MAX_LINE {
                            row.push(*b);
                        } else {
                            oversized = true;
                            row.clear();
                            self.notes
                                .insert("transcript search partial: oversized lines skipped");
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => {
                    failed = true;
                    break;
                }
            }
            match child.try_wait() {
                Ok(Some(status)) if eof => {
                    failed |= !status.success();
                    break;
                }
                Err(_) => {
                    failed = true;
                    break;
                }
                _ => {}
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        if child.try_wait().ok().flatten().is_none() {
            let _ = child.kill();
        }
        let _ = child.wait();
        if failed {
            self.notes
                .insert("transcript search partial: OpenCode SQLite could not be queried");
        }
    }
}
pub(crate) fn content_text(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        return s.into();
    }
    v.as_array()
        .map(|a| {
            a.iter()
                .filter(|b| {
                    matches!(
                        b["type"].as_str(),
                        Some("text" | "input_text" | "output_text")
                    )
                })
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}
pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
pub(crate) fn slug(cwd: &str) -> String {
    cwd.encode_utf16()
        .map(|c| {
            if c < 128 && (c as u8).is_ascii_alphanumeric() {
                char::from(c as u8)
            } else {
                '-'
            }
        })
        .collect()
}
pub(crate) fn timestamp(v: &Value) -> Option<u64> {
    if let Some(t) = v.as_u64() {
        return Some(t);
    }
    let s = v.as_str()?;
    let n = |a, b| {
        let text = s.get(a..b)?;
        text.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| text.parse::<i64>().ok())
            .flatten()
    };
    let (y, m, d, h, minute, sec) = (
        n(0, 4)?,
        n(5, 7)?,
        n(8, 10)?,
        n(11, 13)?,
        n(14, 16)?,
        n(17, 19)?,
    );
    if s.get(4..5)? != "-"
        || s.get(7..8)? != "-"
        || s.get(10..11)? != "T"
        || s.get(13..14)? != ":"
        || s.get(16..17)? != ":"
        || !(1970..=9999).contains(&y)
        || !(1..=12).contains(&m)
        || !(1..=31).contains(&d)
        || h > 23
        || minute > 59
        || sec > 59
    {
        return None;
    }
    let month_days = match m {
        2 => {
            if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) {
                29
            } else {
                28
            }
        }
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if d > month_days {
        return None;
    }
    let mut tail = s.get(19..)?;
    if let Some(fraction) = tail.strip_prefix('.') {
        let rest = fraction.trim_start_matches(|c: char| c.is_ascii_digit());
        if rest == fraction {
            return None;
        }
        tail = rest;
    }
    let offset = if tail == "Z" {
        0
    } else if matches!(tail.as_bytes().first(), Some(b'+' | b'-'))
        && tail.len() == 6
        && tail.get(3..4)? == ":"
    {
        let h = tail.get(1..3)?.parse::<i64>().ok()?;
        let m = tail.get(4..6)?.parse::<i64>().ok()?;
        if !(0..=23).contains(&h) || !(0..=59).contains(&m) {
            return None;
        }
        (h * 3600 + m * 60) * if tail.starts_with('-') { -1 } else { 1 }
    } else {
        return None;
    };
    let year = y - i64::from(m <= 2);
    let era = year / 400;
    let yy = year - era * 400;
    let days = era * 146097 + yy * 365 + yy / 4 - yy / 100
        + (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5
        + d
        - 1
        - 719468;
    u64::try_from(days * 86400 + h * 3600 + minute * 60 + sec - offset).ok()
}

pub(super) fn search(
    state: &Path,
    registry: &Registry,
    projects: &[Project],
    home: &Path,
    words: &[String],
    query: &super::Query,
    budget: Duration,
) -> (Vec<Hit>, Vec<&'static str>) {
    let mut scan = Search {
        until: Instant::now() + budget,
        cutoff: SystemTime::now()
            .checked_sub(Duration::from_secs(query.since_days.saturating_mul(86400)))
            .unwrap_or(UNIX_EPOCH),
        words,
        tools: query.tools,
        hits: vec![],
        notes: HashSet::new(),
        entries: 0,
    };
    let ids: HashSet<_> = projects.iter().map(|p| p.id.as_str()).collect();
    let mut sessions: Vec<Session> = registry
        .agents
        .iter()
        .filter(|a| ids.contains(a.project_id.as_str()))
        .filter_map(|a| {
            Some(Session {
                name: a.name.clone(),
                harness: crate::session::harness(&a.argv).into(),
                conversation: a.conversation.clone()?,
                cwd: a.cwd.clone(),
            })
        })
        .collect();
    scan.jsonl(&state.join("closed.jsonl"), false, |_, _, v| {
        if projects.iter().any(|p| {
            v["project_id"]
                .as_str()
                .map_or(v["project"] == p.name, |id| id == p.id)
        }) && let (Some(name), Some(harness), Some(conversation), Some(cwd)) = (
            v["name"].as_str(),
            v["harness"].as_str(),
            v["conversation"].as_str(),
            v["cwd"].as_str(),
        ) {
            sessions.push(Session {
                name: name.into(),
                harness: harness.into(),
                conversation: conversation.into(),
                cwd: cwd.into(),
            });
        }
    });
    let mut seen = HashSet::new();
    sessions.retain(|s| {
        valid_id(&s.conversation)
            && seen.insert((s.harness.clone(), s.conversation.clone(), s.cwd.clone()))
    });
    let codex = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"));
    let claude = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".claude"));
    let data = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"))
        .join("opencode");
    for s in sessions.iter().filter(|s| s.harness == "claude") {
        let path = claude
            .join("projects")
            .join(slug(&s.cwd))
            .join(format!("{}.jsonl", s.conversation));
        scan.jsonl(&path, true, |scan, line, v| scan.message(s, &path, line, v));
    }
    let codex_sessions: Vec<_> = sessions.iter().filter(|s| s.harness == "codex").collect();
    if !codex_sessions.is_empty() {
        let mut paths: std::collections::HashMap<String, Vec<PathBuf>> =
            std::collections::HashMap::new();
        for directory in ["sessions", "archived_sessions"] {
            scan.walk(&codex.join(directory), |_, path| {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                for s in &codex_sessions {
                    if crate::rollout::matches(&name, &s.conversation) {
                        let candidates = paths.entry(s.conversation.clone()).or_default();
                        if !candidates.iter().any(|candidate| candidate == path) {
                            candidates.push(path.to_owned());
                        }
                    }
                }
            });
        }
        for s in codex_sessions {
            let Some(found) = paths.get(&s.conversation) else {
                continue;
            };
            let path = crate::rollout::choose_best(found, Some(scan.until));
            let Some(path) = path else {
                scan.notes
                    .insert("transcript search partial: rollout selection failed");
                continue;
            };
            let mut identity = false;
            scan.jsonl(&path, true, |scan, line, v| {
                if v["type"] == "session_meta" {
                    identity = v["payload"]["id"] == s.conversation;
                } else if identity {
                    scan.message(s, &path, line, v);
                }
            });
        }
    }
    for s in sessions.iter().filter(|s| s.harness == "opencode") {
        let db = data.join("opencode.db");
        if db.exists() {
            scan.sqlite(s, &db);
        } else {
            // Older OpenCode stores one message and part JSON file per record.
            scan.walk(
                &data.join("storage/message").join(&s.conversation),
                |scan, path| {
                    let Some(m) = scan.record(path, false) else {
                        return;
                    };
                    let Some(id) = m["id"].as_str().filter(|id| valid_id(id)) else {
                        return;
                    };
                    let role = m["role"].as_str().unwrap_or("");
                    let when = m["time"]["created"].as_u64().map(|ms| ms / 1000);
                    scan.walk(&data.join("storage/part").join(id), |scan, path| {
                        if let Some(part) = scan.record(path, true) {
                            scan.opencode_part(s, path, 1, role, when, &part);
                        }
                    });
                },
            );
        }
    }
    let mut notes: Vec<_> = scan.notes.into_iter().collect();
    notes.sort_unstable();
    (rank(scan.hits, MAX_LIMIT), notes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timestamps_and_slug() {
        assert_eq!(
            timestamp(&Value::String("1970-01-01T00:00:00Z".into())),
            Some(0)
        );
        assert_eq!(
            timestamp(&Value::String("2024-02-29T01:02:03.123Z".into())),
            Some(1709168523)
        );
        assert_eq!(
            timestamp(&Value::String("2024-02-29T02:02:03+01:00".into())),
            Some(1709168523)
        );
        assert_eq!(timestamp(&Value::String("broken".into())), None);
        assert_eq!(timestamp(&Value::from(u64::MAX)), Some(u64::MAX));
        assert_eq!(
            timestamp(&Value::String("2024-02-29T01:02:03--1:00".into())),
            None
        );
        assert_eq!(slug("/home/user/a_b.c"), "-home-user-a-b-c");
        assert_eq!(slug("/a/한/😀"), "-a-----");
    }
    #[test]
    fn oversized_line_is_skipped_without_losing_the_following_message() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("log.jsonl");
        fs::write(
            &path,
            format!("{}\n{{\"ok\":true}}\n", "x".repeat(MAX_LINE * 2)),
        )
        .unwrap();
        let mut scan = Search {
            until: Instant::now() + Duration::from_secs(2),
            cutoff: UNIX_EPOCH,
            words: &[],
            tools: false,
            hits: vec![],
            notes: HashSet::new(),
            entries: 0,
        };
        let mut got = vec![];
        scan.jsonl(&path, true, |_, n, v| got.push((n, v)));
        assert_eq!(got, [(2, serde_json::json!({"ok":true}))]);
        assert!(scan.notes.iter().any(|s| s.contains("oversized")));
        // Exactly the cap is accepted with or without a final newline.
        let edge = serde_json::json!({"text":"x".repeat(MAX_LINE - 11)}).to_string();
        assert_eq!(edge.len(), MAX_LINE);
        for suffix in ["", "\n"] {
            fs::write(&path, format!("{edge}{suffix}")).unwrap();
            let mut count = 0;
            scan.jsonl(&path, true, |_, _, _| count += 1);
            assert_eq!(count, 1);
        }
        scan.until = Instant::now();
        assert!(!scan.ready());
        assert!(scan.notes.iter().any(|s| s.contains("time budget")));
    }
}
