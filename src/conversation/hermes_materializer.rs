use super::hermes_resolver::{self, Stamp};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{Seek, SeekFrom, Write},
    os::unix::fs::FileExt,
    path::Path,
    sync::Arc,
};

const PAGE: usize = 8 * 1024 * 1024;
const LINE: usize = 32 * super::MAX_LINE;
type Fingerprint = [u8; 32];

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refresh {
    Unchanged,
    Append,
    Rewrite,
}

struct Spool {
    file: File,
}
impl Spool {
    fn new(directory: &Path) -> Result<Self> {
        Ok(Self {
            file: super::anonymous(directory)?,
        })
    }
}

struct Row {
    offset: u64,
    length: usize,
    id: i64,
    session: String,
    order: Option<i64>,
    uid: Option<String>,
    absorbed: Vec<String>,
    time: String,
    active: bool,
    compacted: bool,
    summary: bool,
    note: bool,
    model_only: bool,
    tool: bool,
    fingerprint: Fingerprint,
}
impl Row {
    fn from_value(value: &Value, offset: u64, length: usize) -> Result<Self> {
        ensure!(
            value["identity_truncated"] != 1,
            "Hermes message identity exceeds its bounded record"
        );
        Ok(Self {
            offset,
            length,
            id: value["id"]
                .as_i64()
                .context("Hermes message has no row id")?,
            session: value["session"]
                .as_str()
                .context("Hermes message has no session")?
                .into(),
            order: value["order"].as_i64(),
            uid: value["uid"].as_str().map(Into::into),
            absorbed: value["absorbed"]
                .as_str()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default(),
            time: value["time"].to_string(),
            active: value["active"] == 1,
            compacted: value["compacted"] == 1,
            summary: value["summary"] == 1,
            note: value["summary"] == 1 || value["kind"] == "compression_summary",
            model_only: value["model_only"] == 1
                || value["model_only"] == true
                || value["metadata"]
                    .as_str()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .is_some_and(|v| v["model_only"] == true),
            tool: value["role"] == "tool",
            fingerprint: Sha256::digest(super::hermes_display_key(value).as_bytes()).into(),
        })
    }
    fn bytes(&self) -> usize {
        self.session.capacity()
            + self.uid.as_ref().map_or(0, String::capacity)
            + self.time.capacity()
            + self.absorbed.capacity() * std::mem::size_of::<String>()
            + self.absorbed.iter().map(String::capacity).sum::<usize>()
    }
}

struct Ledger {
    raw: File,
    rows: Vec<Row>,
}
impl Ledger {
    fn new(directory: &Path) -> Result<Self> {
        Ok(Self {
            raw: super::anonymous(directory)?,
            rows: Vec::new(),
        })
    }
    fn push(&mut self, value: Value) -> Result<()> {
        let bytes = serde_json::to_vec(&value)?;
        ensure!(
            bytes.len() < LINE,
            "Hermes derived record exceeds its bounded line"
        );
        let offset = self.raw.seek(SeekFrom::End(0))?;
        self.raw.write_all(&bytes)?;
        self.rows
            .push(Row::from_value(&value, offset, bytes.len())?);
        Ok(())
    }
    fn value(&self, row: usize) -> Result<Value> {
        let row = &self.rows[row];
        let mut bytes = vec![0; row.length];
        self.raw.read_exact_at(&mut bytes, row.offset)?;
        Ok(serde_json::from_slice(&bytes)?)
    }
    fn compacted(&self) -> usize {
        self.rows.iter().filter(|r| r.compacted).count()
    }
    fn same_key(&self, left: usize, other: &Self, right: usize) -> Result<bool> {
        Ok(super::hermes_display_key(&self.value(left)?)
            == super::hermes_display_key(&other.value(right)?))
    }
}

#[derive(Default)]
struct Keys {
    uids: HashSet<String>,
    slots: HashSet<(String, i64)>,
    fingerprints: HashMap<Fingerprint, Vec<usize>>,
}
impl Keys {
    fn insert(&mut self, row: &Row, index: usize) {
        if let Some(uid) = &row.uid {
            self.uids.insert(uid.clone());
        }
        if let Some(order) = row.order {
            self.slots.insert((row.session.clone(), order));
        }
        self.fingerprints
            .entry(row.fingerprint)
            .or_default()
            .push(index);
    }
    fn from_ledger(ledger: &Ledger) -> Self {
        let mut keys = Self::default();
        for (index, row) in ledger.rows.iter().enumerate() {
            keys.insert(row, index);
        }
        keys
    }
    fn bytes(&self) -> usize {
        self.uids.capacity() * std::mem::size_of::<String>()
            + self.uids.iter().map(String::capacity).sum::<usize>()
            + self.slots.capacity() * std::mem::size_of::<(String, i64)>()
            + self.slots.iter().map(|(s, _)| s.capacity()).sum::<usize>()
            + self.fingerprints.capacity() * std::mem::size_of::<(Fingerprint, Vec<usize>)>()
            + self
                .fingerprints
                .values()
                .map(|v| v.capacity() * std::mem::size_of::<usize>())
                .sum::<usize>()
    }
}

pub(super) struct Source {
    visible: Spool,
    ledger: Ledger,
    keys: Keys,
    stamp: Option<Stamp>,
    charged: usize,
    directory: Arc<super::storage::Directory>,
}
impl Source {
    pub(super) fn new() -> Result<Self> {
        let directory = super::storage::Directory::for_anonymous()
            .context("local Hermes transcript scratch unavailable")?;
        Ok(Self {
            visible: Spool::new(directory.path())?,
            ledger: Ledger::new(directory.path())?,
            directory,
            keys: Keys::default(),
            stamp: None,
            charged: 0,
        })
    }
    pub(super) fn file(&self) -> &File {
        &self.visible.file
    }
    pub(super) fn resident_bytes(&self) -> usize {
        self.charged
    }
    fn charge(&self) -> usize {
        self.ledger.rows.capacity() * std::mem::size_of::<Row>()
            + self.ledger.rows.iter().map(Row::bytes).sum::<usize>()
            + self.keys.bytes()
            + self.stamp.as_ref().map_or(0, |s| {
                s.tip.capacity()
                    + s.segments.capacity() * std::mem::size_of::<super::hermes_resolver::Segment>()
                    + s.segments.iter().map(|r| r.id.capacity()).sum::<usize>()
            })
    }
    pub(super) fn refresh(
        &mut self,
        requested: &str,
        mut stamp: Stamp,
        mut query: impl FnMut(&str) -> Result<String>,
    ) -> Result<Refresh> {
        if self.stamp.as_ref() == Some(&stamp) {
            return Ok(Refresh::Unchanged);
        }
        for attempt in 0..2 {
            let append = self
                .stamp
                .as_ref()
                .is_some_and(|old| append_stamp(old, &stamp));
            let mut staged = fetch(
                self.directory.path(),
                &stamp,
                if append { self.stamp.as_ref() } else { None },
                &mut query,
            )?;
            let fast = append && self.fast_append(&staged, &stamp)?;
            if append && !fast {
                staged = fetch(self.directory.path(), &stamp, None, &mut query)?;
            }
            let mut candidate = Spool::new(self.directory.path())?;
            if fast {
                for index in 0..staged.rows.len() {
                    if staged.rows[index].model_only {
                        continue;
                    }
                    emit(&staged.value(index)?, &mut candidate.file)?;
                }
            } else {
                staged.rows.sort_by_key(|row| row.id);
                // The rendered turns can survive compaction unchanged. Keep its native
                // identity in the derived bytes verified by the shared checkpoint store.
                let epoch = json!({"_hermes_epoch": {
                    "tip": stamp.tip,
                    "segments": stamp.segments.iter().map(|s| json!([s.id, s.rewind, s.generation])).collect::<Vec<_>>(),
                    "compacted": staged.compacted()
                }});
                candidate.file.write_all(&serde_json::to_vec(&epoch)?)?;
                candidate.file.write_all(b"\n")?;
                project(&staged, &mut candidate.file)?;
            }
            candidate.file.flush()?;
            let after = hermes_resolver::probe(requested, &mut query)?;
            let coherent = match &after {
                Some(after) if after == &stamp => true,
                Some(after) => deferred_append(&stamp, after, &mut query)?,
                None => false,
            };
            if !coherent {
                if attempt == 0
                    && let Some(after) = after
                {
                    stamp = after;
                    continue;
                }
                if self.stamp.is_some() {
                    return Ok(Refresh::Unchanged);
                }
                bail!("Hermes transcript changed during its bounded read; retry");
            }
            let structural = self.stamp.as_ref().is_none_or(|old| structure(old, &stamp))
                || (!fast && self.ledger.compacted() != staged.compacted());
            let raw_offset = if fast {
                let offset = self.ledger.raw.seek(SeekFrom::End(0))?;
                append_file(&mut self.ledger.raw, &mut staged.raw, 0, offset)?;
                Some(offset)
            } else {
                None
            };
            let published = if fast {
                let old_len = self.visible.file.metadata()?.len();
                let new_len = candidate.file.metadata()?.len();
                if new_len == 0 {
                    Ok(Refresh::Unchanged)
                } else {
                    append_file(&mut self.visible.file, &mut candidate.file, 0, old_len)
                        .map(|()| Refresh::Append)
                }
            } else {
                publish(&mut self.visible, &mut candidate, structural)
            };
            let result = match published {
                Ok(result) => result,
                Err(error) => {
                    if let Some(offset) = raw_offset {
                        let _ = self.ledger.raw.set_len(offset);
                    }
                    return Err(error);
                }
            };
            if let Some(offset) = raw_offset {
                let first = self.ledger.rows.len();
                for (n, mut row) in staged.rows.into_iter().enumerate() {
                    row.offset += offset;
                    self.keys.insert(&row, first + n);
                    self.ledger.rows.push(row);
                }
            } else {
                self.keys = Keys::from_ledger(&staged);
                self.ledger = staged;
            }
            self.stamp = Some(stamp);
            self.charged = self.charge();
            return Ok(result);
        }
        unreachable!()
    }
    fn fast_append(&self, suffix: &Ledger, stamp: &Stamp) -> Result<bool> {
        let old = self.stamp.as_ref().unwrap();
        for (before, after) in old.segments.iter().zip(&stamp.segments) {
            let active = suffix
                .rows
                .iter()
                .filter(|r| r.session == after.id && r.active)
                .count() as i64;
            if after.active_count - before.active_count != active {
                return Ok(false);
            }
        }
        let mut new = Keys::default();
        for (index, row) in suffix.rows.iter().enumerate() {
            if !row.active
                || row.compacted
                || row.note
                || !row.absorbed.is_empty()
                || self.ledger.rows.last().is_some_and(|old| row.id <= old.id)
                || row
                    .uid
                    .as_ref()
                    .is_some_and(|u| self.keys.uids.contains(u) || new.uids.contains(u))
                || row.order.is_some_and(|order| {
                    self.keys.slots.contains(&(row.session.clone(), order))
                        || new.slots.contains(&(row.session.clone(), order))
                })
            {
                return Ok(false);
            }
            if let Some(prior) = self.keys.fingerprints.get(&row.fingerprint) {
                for &old in prior {
                    if self.ledger.same_key(old, suffix, index)? {
                        return Ok(false);
                    }
                }
            }
            if let Some(prior) = new.fingerprints.get(&row.fingerprint) {
                for &old in prior {
                    if suffix.same_key(old, suffix, index)? {
                        return Ok(false);
                    }
                }
            }
            new.insert(row, index);
        }
        Ok(true)
    }
}

fn structure(old: &Stamp, new: &Stamp) -> bool {
    old.tip != new.tip
        || old.segments.len() != new.segments.len()
        || old
            .segments
            .iter()
            .zip(&new.segments)
            .any(|(a, b)| a.id != b.id || a.rewind != b.rewind || a.generation != b.generation)
}
fn append_stamp(old: &Stamp, new: &Stamp) -> bool {
    !structure(old, new)
        && old.segments.iter().zip(&new.segments).all(|(a, b)| {
            a.revision == b.revision && a.max_id <= b.max_id && a.active_count <= b.active_count
        })
}

fn guarded(column: &str) -> String {
    format!(
        "CASE WHEN length(CAST(m.{column} AS BLOB))<={} THEN CASE WHEN typeof(m.{column})='blob' THEN CAST(m.{column} AS TEXT) ELSE m.{column} END END",
        super::MAX_LINE
    )
}
fn payload() -> String {
    let fields = [
        ("role", "role"),
        ("content", "content"),
        ("calls", "tool_calls"),
        ("callid", "tool_call_id"),
        ("name", "tool_name"),
        ("uid", "message_uid"),
        ("absorbed", "absorbed_message_uids"),
        ("kind", "display_kind"),
        ("metadata", "display_metadata"),
        ("time", "timestamp"),
    ];
    let mut fields = fields
        .into_iter()
        .map(|(key, column)| format!("'{key}',{}", guarded(column)))
        .collect::<Vec<_>>();
    fields.push("'id',m.id,'session',m.session_id,'active',m.active,'compacted',m.compacted,'order',m.display_order,'summary',m._compressed_summary".into());
    fields.push("'model_only',CASE WHEN COALESCE(json_extract(CASE WHEN json_valid(m.display_metadata) THEN m.display_metadata ELSE json_object() END,'$.model_only'),0)=0 THEN 0 ELSE 1 END".into());
    fields.push(format!("'identity_truncated',CASE WHEN length(CAST(m.message_uid AS BLOB))>{0} OR length(CAST(m.absorbed_message_uids AS BLOB))>{0} THEN 1 ELSE 0 END",super::MAX_LINE));
    format!("json_object({})", fields.join(","))
}
fn fetch(
    directory: &Path,
    stamp: &Stamp,
    old: Option<&Stamp>,
    query: &mut impl FnMut(&str) -> Result<String>,
) -> Result<Ledger> {
    let mut ledger = Ledger::new(directory)?;
    let estimate = [
        "role",
        "content",
        "tool_calls",
        "tool_call_id",
        "tool_name",
        "message_uid",
        "absorbed_message_uids",
        "display_kind",
        "display_metadata",
        "timestamp",
    ]
    .into_iter()
    .map(|column| format!("COALESCE(length(CAST(({}) AS BLOB)),0)", guarded(column)))
    .collect::<Vec<_>>()
    .join("+");
    let payload = payload();
    for (n, segment) in stamp.segments.iter().enumerate() {
        let mut cursor = old.map_or(0, |s| s.segments[n].max_id);
        while cursor < segment.max_id {
            let plan = query(&format!(
                "SELECT json_object('id',m.id,'bytes',2048+6*({estimate})) FROM messages m INDEXED BY idx_messages_session_id WHERE m.session_id='{}' AND m.id>{cursor} AND m.id<={} ORDER BY m.id LIMIT 128;",
                segment.id, segment.max_id
            ))?;
            let mut ids = Vec::new();
            let mut bytes = 0usize;
            for line in plan.lines().filter(|l| !l.is_empty()) {
                let row: Value = serde_json::from_str(line)?;
                let id = row["id"].as_i64().context("Hermes page has no id")?;
                let size = row["bytes"].as_u64().context("Hermes page has no length")? as usize;
                ensure!(
                    id > cursor && id <= segment.max_id && ids.last().is_none_or(|old| id > *old),
                    "Hermes page IDs changed"
                );
                ensure!(
                    size < LINE,
                    "Hermes record exceeds its bounded derived line"
                );
                if !ids.is_empty() && bytes.saturating_add(size) > PAGE {
                    break;
                }
                ids.push(id);
                bytes += size;
            }
            let Some(&end) = ids.last() else { break };
            let rows = query(&format!(
                "SELECT {payload} FROM messages m INDEXED BY idx_messages_session_id WHERE m.session_id='{}' AND m.id>{cursor} AND m.id<={end} ORDER BY m.id LIMIT 128;",
                segment.id
            ))?;
            ensure!(
                rows.len() <= LINE,
                "Hermes payload page exceeds its bounded response"
            );
            let mut seen = Vec::new();
            for line in rows.lines().filter(|l| !l.is_empty()) {
                ensure!(line.len() < LINE, "Hermes payload line exceeds its bound");
                let row: Value = serde_json::from_str(line)?;
                ensure!(
                    row["session"].as_str() == Some(&segment.id),
                    "Hermes payload session changed"
                );
                seen.push(row["id"].as_i64().context("Hermes payload has no id")?);
                ledger.push(row)?;
            }
            ensure!(
                seen == ids,
                "Hermes payload rows changed during its bounded read"
            );
            cursor = end;
        }
    }
    ledger.rows.sort_by_key(|row| row.id);
    Ok(ledger)
}

fn deferred_append(
    before: &Stamp,
    after: &Stamp,
    query: &mut impl FnMut(&str) -> Result<String>,
) -> Result<bool> {
    if !append_stamp(before, after) {
        return Ok(false);
    }
    for (a, b) in before.segments.iter().zip(&after.segments) {
        if a.max_id == b.max_id {
            if a.active_count != b.active_count {
                return Ok(false);
            }
            continue;
        }
        let rows = query(&format!(
            "SELECT json_object('total',COUNT(*),'active',COALESCE(SUM(active=1),0),'special',COALESCE(SUM(compacted=1 OR _compressed_summary=1),0)) FROM messages INDEXED BY idx_messages_session_id WHERE session_id='{}' AND id>{} AND id<={};",
            a.id, a.max_id, b.max_id
        ))?;
        let counts: Value = serde_json::from_str(rows.trim())?;
        if counts["special"] != 0
            || counts["active"].as_i64() != Some(b.active_count - a.active_count)
            || counts["total"] != counts["active"]
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn emit(row: &Value, output: &mut File) -> Result<()> {
    if row["summary"] == 1 || row["kind"] == "compression_summary" {
        let note = json!({"role":"note","content":null,"calls":null,"callid":null,"name":null,"time":row["time"],"summary":1,"kind":"compression_summary"});
        output.write_all(&serde_json::to_vec(&note)?)?;
        output.write_all(b"\n")?;
        let text = super::hermes_text(row);
        if let Some(prior) = super::hermes_carrier_text(&text) {
            let mut carrier = row.clone();
            carrier["content"] = json!(prior);
            carrier["summary"] = json!(0);
            carrier["kind"] = Value::Null;
            emit(&carrier, output)?;
        }
        return Ok(());
    }
    let mut entries = Vec::new();
    super::hermes_message(row, &mut entries, super::InputMode::Presence);
    if entries.is_empty() {
        return Ok(());
    }
    let role = row["role"].as_str().unwrap_or_default();
    let canonical = json!({"role":row["role"],"content":row["content"],"calls":if role=="assistant" {&row["calls"]} else {&Value::Null},
        "callid":if role=="tool" {&row["callid"]} else {&Value::Null},"name":null,"time":row["time"],"summary":0,"kind":null});
    let line = serde_json::to_vec(&canonical)?;
    ensure!(line.len() < LINE, "Hermes canonical line exceeds its bound");
    output.write_all(&line)?;
    output.write_all(b"\n")?;
    Ok(())
}

#[derive(Hash, PartialEq, Eq)]
enum Slot {
    Ordered(String, i64),
    Content(Fingerprint),
}
fn project(ledger: &Ledger, output: &mut File) -> Result<()> {
    let mut visible = HashMap::new();
    let mut slots: HashMap<Slot, Vec<usize>> = HashMap::new();
    let mut selected = Vec::<usize>::new();
    let mut original_tools: HashMap<(&str, &str, &str), i64> = HashMap::new();
    for (index, row) in ledger.rows.iter().enumerate() {
        if let Some(uid) = row.uid.as_deref() {
            visible.insert(uid, row.active || row.compacted);
            for uid in &row.absorbed {
                visible.insert(uid.as_str(), row.active || row.compacted);
            }
        }
        if (!row.active && !row.compacted) || row.model_only {
            continue;
        }
        if row.tool
            && row.compacted
            && !row.active
            && let (Some(uid), Some(order)) = (row.uid.as_deref(), row.order)
        {
            original_tools
                .entry((&row.session, uid, &row.time))
                .and_modify(|old| *old = (*old).min(order))
                .or_insert(order);
        }
        let key = row.order.map_or(Slot::Content(row.fingerprint), |order| {
            Slot::Ordered(row.session.clone(), order)
        });
        let bucket = slots.entry(key).or_default();
        let mut found = None;
        for &candidate in bucket.iter() {
            if row.order.is_some() || ledger.same_key(index, ledger, selected[candidate])? {
                found = Some(candidate);
                break;
            }
        }
        if let Some(candidate) = found {
            let prior = &ledger.rows[selected[candidate]];
            if (row.active, row.id) > (prior.active, prior.id) {
                selected[candidate] = index;
            }
        } else {
            bucket.push(selected.len());
            selected.push(index);
        }
    }
    let mut identities: HashMap<Fingerprint, Vec<usize>> = HashMap::new();
    let mut first_uid = HashMap::new();
    let mut display = Vec::<(usize, usize)>::new();
    for index in selected {
        let row = &ledger.rows[index];
        if row
            .uid
            .as_deref()
            .is_some_and(|uid| visible.get(uid) == Some(&false))
        {
            continue;
        }
        if row.tool
            && let Some(uid) = row.uid.as_deref()
            && original_tools
                .get(&(&*row.session, uid, &*row.time))
                .is_some_and(|first| row.order.is_some_and(|order| *first < order))
        {
            continue;
        }
        let mut identity = index;
        if let Some(uid) = row.uid.as_deref() {
            if row.summary {
                if let Some(first) = first_uid.get(uid) {
                    identity = *first;
                }
            } else {
                first_uid.entry(uid).or_insert(index);
            }
        }
        let bucket = identities
            .entry(ledger.rows[identity].fingerprint)
            .or_default();
        let mut found = None;
        for &candidate in bucket.iter() {
            if ledger.same_key(identity, ledger, display[candidate].1)? {
                found = Some(candidate);
                break;
            }
        }
        if let Some(candidate) = found {
            let old = &ledger.rows[display[candidate].0];
            if (row.active, row.id) > (old.active, old.id) {
                display[candidate].0 = index;
            }
        } else {
            bucket.push(display.len());
            display.push((index, identity));
        }
    }
    for (index, _) in display {
        emit(&ledger.value(index)?, output)?;
    }
    Ok(())
}

fn append_file(target: &mut File, source: &mut File, offset: u64, original: u64) -> Result<()> {
    target.seek(SeekFrom::End(0))?;
    source.seek(SeekFrom::Start(offset))?;
    if let Err(error) = std::io::copy(source, target) {
        let _ = target.set_len(original);
        return Err(error.into());
    }
    Ok(())
}
fn publish(current: &mut Spool, candidate: &mut Spool, structural: bool) -> Result<Refresh> {
    let old_len = current.file.metadata()?.len();
    let new_len = candidate.file.metadata()?.len();
    let prefix = if old_len > new_len {
        false
    } else {
        let mut offset = 0;
        let mut a = vec![0; 64 * 1024];
        let mut b = vec![0; 64 * 1024];
        let mut same = true;
        while offset < old_len {
            let n = (old_len - offset).min(a.len() as u64) as usize;
            current.file.read_exact_at(&mut a[..n], offset)?;
            candidate.file.read_exact_at(&mut b[..n], offset)?;
            if a[..n] != b[..n] {
                same = false;
                break;
            }
            offset += n as u64;
        }
        same
    };
    if !structural && prefix {
        if old_len == new_len {
            return Ok(Refresh::Unchanged);
        }
        append_file(&mut current.file, &mut candidate.file, old_len, old_len)?;
        return Ok(Refresh::Append);
    }
    std::mem::swap(&mut current.file, &mut candidate.file);
    Ok(Refresh::Rewrite)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{MetadataExt, PermissionsExt},
        path::PathBuf,
    };

    struct Database {
        _root: tempfile::TempDir,
        path: PathBuf,
    }
    impl Database {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("state.db");
            let db = Self { _root: root, path };
            db.write(&format!("{}\nCREATE INDEX IF NOT EXISTS idx_messages_session_id ON messages(session_id,id);\nCREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id,timestamp);\nCREATE INDEX IF NOT EXISTS idx_sessions_parent ON sessions(parent_session_id);",
                include_str!("../../tests/fixtures/hermes/schema.sql")));
            db.write("INSERT INTO sessions(id,source,title,started_at,message_count) VALUES('private','cli','pctl-materializer',1,2);
                INSERT INTO messages(session_id,role,content,timestamp,display_order,message_uid) VALUES('private','user','Question',1,1,'user-1'),('private','assistant','Answer',2,2,'assistant-1');");
            db
        }
        fn write(&self, query: &str) {
            let output = crate::child_command("sqlite3")
                .arg(&self.path)
                .arg(query)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        fn query(&self, query: &str) -> Result<String> {
            super::super::sqlite(&self.path, query)
        }
        fn stamp(&self) -> Stamp {
            hermes_resolver::probe("pctl-materializer", |q| self.query(q))
                .unwrap()
                .unwrap()
        }
        fn refresh(&self, source: &mut Source) -> Refresh {
            source
                .refresh("pctl-materializer", self.stamp(), |q| self.query(q))
                .unwrap()
        }
    }
    fn contents(source: &Source) -> String {
        let mut bytes = vec![0; source.file().metadata().unwrap().len() as usize];
        source.file().read_exact_at(&mut bytes, 0).unwrap();
        String::from_utf8(bytes).unwrap()
    }
    fn inode(source: &Source) -> u64 {
        source.file().metadata().unwrap().ino()
    }

    #[test]
    fn materialized_data_is_private_and_anonymous_even_before_source_drop() {
        let source = Source::new().unwrap();
        let directory = source.directory.path().to_path_buf();
        assert_eq!(
            source.file().metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            source.file().metadata().unwrap().nlink(),
            0,
            "canonical data is anonymous even if the process exits without dropping static caches"
        );
        assert_eq!(source.ledger.raw.metadata().unwrap().nlink(), 0);
        drop(source);
        assert!(directory.exists());
    }

    #[test]
    fn malformed_content_cannot_hide_valid_chat_rows() {
        let db = Database::new();
        db.write("INSERT INTO messages(session_id,role,content,timestamp,display_order,message_uid) VALUES('private','assistant',x'4869',3,3,'blob'),('private','assistant',CAST(x'ff' AS TEXT),4,4,'invalid'); UPDATE sessions SET message_count=4 WHERE id='private';");
        let mut source = Source::new().unwrap();
        assert_eq!(db.refresh(&mut source), Refresh::Rewrite);
        let text = contents(&source);
        assert!(text.contains("Question") && text.contains("Answer") && text.contains("Hi"));
        assert!(text.contains('\u{fffd}'));
    }
    #[test]
    fn anonymous_hermes_spools_use_a_preexisting_directory() {
        let source = Source::new().unwrap();
        assert!(
            !source
                .directory
                .path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("pctl-transcript-")
        );
    }
    #[test]
    fn unchanged_and_api_sidecar_revalidation_keep_the_visible_file() {
        let db = Database::new();
        let mut source = Source::new().unwrap();
        assert_eq!(db.refresh(&mut source), Refresh::Rewrite);
        let before = contents(&source);
        let identity = inode(&source);
        assert_eq!(
            source
                .refresh("pctl-materializer", db.stamp(), |_| panic!(
                    "unchanged stamp fetched SQLite bodies"
                ))
                .unwrap(),
            Refresh::Unchanged
        );
        db.write("UPDATE messages SET api_content='Backfilled only for the model' WHERE message_uid='user-1'; UPDATE sessions SET transcript_revision=transcript_revision+1 WHERE id='private';");
        assert_eq!(db.refresh(&mut source), Refresh::Unchanged);
        assert_eq!(contents(&source), before);
        assert_eq!(inode(&source), identity);
        assert!(source.resident_bytes() > 0);
    }

    #[test]
    fn append_fetches_only_the_suffix_and_rewrite_replaces_the_inode_once() {
        let db = Database::new();
        let mut source = Source::new().unwrap();
        db.refresh(&mut source);
        let before = contents(&source);
        let identity = inode(&source);
        let cursor = db.stamp().segments[0].max_id;
        db.write("INSERT INTO messages(session_id,role,content,timestamp,display_order,message_uid) VALUES('private','user','Follow up',3,3,'user-2'); UPDATE sessions SET message_count=message_count+1 WHERE id='private';");
        let mut payload_queries = Vec::new();
        let result = source
            .refresh("pctl-materializer", db.stamp(), |q| {
                if q.contains("'content',") {
                    payload_queries.push(q.to_string());
                }
                db.query(q)
            })
            .unwrap();
        assert_eq!(result, Refresh::Append);
        assert_eq!(payload_queries.len(), 1);
        assert!(payload_queries[0].contains(&format!("m.id>{cursor}")));
        assert!(contents(&source).starts_with(&before));
        assert_eq!(inode(&source), identity);
        db.write("UPDATE messages SET content='Rewritten question' WHERE message_uid='user-1'; UPDATE sessions SET transcript_revision=transcript_revision+1 WHERE id='private';");
        assert_eq!(db.refresh(&mut source), Refresh::Rewrite);
        assert_ne!(inode(&source), identity);
        let rewritten = inode(&source);
        assert_eq!(db.refresh(&mut source), Refresh::Unchanged);
        assert_eq!(inode(&source), rewritten);
    }

    #[test]
    fn structural_compaction_reaches_the_checkpoint_even_with_identical_display() {
        let db = Database::new();
        let mut source = Source::new().unwrap();
        db.refresh(&mut source);
        let before = contents(&source);
        db.write("UPDATE messages SET active=0,compacted=1;
          INSERT INTO messages(session_id,role,content,timestamp,display_order,message_uid)
          SELECT session_id,role,content,timestamp,display_order,message_uid FROM messages WHERE message_uid='user-1';");
        assert_eq!(db.refresh(&mut source), Refresh::Rewrite);
        let compacted = contents(&source);
        assert_ne!(
            compacted, before,
            "generic source fingerprint must see native compaction"
        );
        let mut reopened = Source::new().unwrap();
        db.refresh(&mut reopened);
        assert_eq!(
            contents(&reopened),
            compacted,
            "reopening preserves the checkpoint source"
        );
    }

    #[test]
    fn compaction_keeps_the_native_display_and_changes_the_inode_once() {
        let db = Database::new();
        let mut source = Source::new().unwrap();
        db.refresh(&mut source);
        let identity = inode(&source);
        db.write("UPDATE messages SET active=0,compacted=1;
          INSERT INTO messages(session_id,role,content,timestamp,display_order,message_uid,_compressed_summary) VALUES('private','user','Question',1,1,'user-1',0),('private','assistant','First summary body',3,3,'summary-1',1);
          UPDATE sessions SET message_count=2 WHERE id='private';");
        assert_eq!(db.refresh(&mut source), Refresh::Rewrite);
        let rows = contents(&source)
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|row| row["_hermes_epoch"].is_null())
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["content"], "Question");
        assert_eq!(rows[1]["content"], "Answer");
        assert_eq!(rows[2]["kind"], "compression_summary");
        assert_eq!(rows[2]["content"], Value::Null);
        assert_ne!(inode(&source), identity);
        let compacted = inode(&source);
        assert_eq!(db.refresh(&mut source), Refresh::Unchanged);
        assert_eq!(inode(&source), compacted);
    }

    #[test]
    fn payload_pages_stay_bounded_and_model_only_survives_a_large_metadata_field() {
        let db = Database::new();
        db.write("INSERT INTO messages(session_id,role,content,timestamp,display_order,message_uid) VALUES('private','tool',CAST(zeroblob(900000) AS TEXT),3,3,'tool-1'),('private','tool',CAST(zeroblob(900000) AS TEXT),4,4,'tool-2'); UPDATE sessions SET message_count=4 WHERE id='private';");
        db.write(&format!("INSERT INTO messages(session_id,role,content,timestamp,display_order,message_uid,display_metadata) VALUES('private','user','Hidden from display',5,5,'hidden',json_object('model_only',json('true'),'padding',hex(zeroblob({})))); UPDATE sessions SET message_count=5 WHERE id='private';",super::super::MAX_LINE));
        let mut source = Source::new().unwrap();
        let mut pages = 0;
        assert_eq!(
            source
                .refresh("pctl-materializer", db.stamp(), |q| {
                    let rows = db.query(q)?;
                    if q.contains("'content',") {
                        pages += 1;
                        assert!(rows.len() <= LINE);
                    }
                    Ok(rows)
                })
                .unwrap(),
            Refresh::Rewrite
        );
        assert!(pages >= 2);
        assert!(!contents(&source).contains("Hidden from display"));
    }

    #[test]
    fn model_only_append_changes_no_visible_bytes() {
        let db = Database::new();
        let mut source = Source::new().unwrap();
        db.refresh(&mut source);
        let before = contents(&source);
        let identity = inode(&source);
        db.write("INSERT INTO messages(session_id,role,content,timestamp,display_order,message_uid,display_metadata) VALUES('private','user','Hidden append',3,3,'hidden-append','{\"model_only\":true}'); UPDATE sessions SET message_count=3 WHERE id='private';");
        assert_eq!(db.refresh(&mut source), Refresh::Unchanged);
        assert_eq!(contents(&source), before);
        assert_eq!(inode(&source), identity);
    }

    #[test]
    fn fingerprint_collisions_are_compared_against_raw_rows() {
        let source = Source::new().unwrap();
        let mut ledger = Ledger::new(source.directory.path()).unwrap();
        for (id, content) in [(1, "First"), (2, "Second")] {
            ledger
                .push(
                    json!({"id": id, "session": "private", "role": "user", "content": content,
                "time": 1, "active": 1, "compacted": 0}),
                )
                .unwrap();
        }
        ledger.rows[1].fingerprint = ledger.rows[0].fingerprint;
        let mut output = Spool::new(source.directory.path()).unwrap();
        project(&ledger, &mut output.file).unwrap();
        let mut bytes = vec![0; output.file.metadata().unwrap().len() as usize];
        output.file.read_exact_at(&mut bytes, 0).unwrap();
        let rows = String::from_utf8(bytes).unwrap();
        assert_eq!(rows.lines().count(), 2);
        assert!(rows.contains("First") && rows.contains("Second"));
    }

    #[test]
    fn unstable_revalidation_preserves_a_complete_visible_projection() {
        let db = Database::new();
        let mut source = Source::new().unwrap();
        db.refresh(&mut source);
        let before = contents(&source);
        let identity = inode(&source);
        db.write("UPDATE messages SET content='A revision racing the reader' WHERE message_uid='user-1'; UPDATE sessions SET transcript_revision=transcript_revision+1 WHERE id='private';");
        let result=source.refresh("pctl-materializer",db.stamp(),|q| {
            if q.contains("WITH RECURSIVE chosen") { db.write("UPDATE sessions SET transcript_revision=transcript_revision+1 WHERE id='private';"); }
            db.query(q)
        }).unwrap();
        assert_eq!(result, Refresh::Unchanged);
        assert_eq!(contents(&source), before);
        assert_eq!(inode(&source), identity);
    }
}
