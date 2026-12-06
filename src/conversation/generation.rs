//! A transcript epoch belongs to its verified history, rather than a reader process.
use super::{Entry, Read};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::hash::Hasher;
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

pub(super) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
/// Record boundaries let a saved prefix resume after appends without persisting raw tail bytes.
pub(super) fn append(previous: u64, record: u64) -> u64 {
    twox_hash::XxHash3_64::oneshot_with_seed(previous, &record.to_le_bytes())
}
fn entries_digest(entries: impl IntoIterator<Item = impl Serialize>) -> String {
    struct Writer(twox_hash::XxHash3_64);
    impl io::Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.write(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut out = Writer(twox_hash::XxHash3_64::default());
    for entry in entries {
        serde_json::to_writer(&mut out, &entry).expect("transcript entries serialize");
        out.0.write(&[0]);
    }
    format!("{:016x}", out.0.finish())
}

#[derive(Serialize, Deserialize)]
enum Last {
    Agent,
    Detail(String),
    Tool(String),
}
#[derive(Serialize, Deserialize)]
enum Piece {
    Exact {
        count: usize,
        digest: String,
        mutable: bool,
    },
    Pending(String),
    Last(Last),
}
/// Immutable stretches collapse to one digest. Only outstanding tools need separate markers;
/// neither transcript text nor the complete sequence of historical parts is stored.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct Continuity(Vec<Piece>);
impl Continuity {
    pub(super) fn new(previous: &[Entry]) -> Self {
        let Some(last) = previous
            .iter()
            .rposition(|e| !matches!(e, Entry::Status(..) | Entry::Result { .. }))
        else {
            return Self::default();
        };
        let agent = matches!(
            previous[last],
            Entry::Agent(..) | Entry::Detail(..) | Entry::Tool { .. }
        );
        if !agent {
            return Self(vec![Piece::Exact {
                count: last + 1,
                digest: entries_digest(&previous[..=last]),
                mutable: false,
            }]);
        }
        let start = previous[..=last]
            .iter()
            .rposition(|e| matches!(e, Entry::Person(..) | Entry::Note(..)))
            .map_or(0, |i| i + 1);
        let mut pieces = vec![];
        if start > 0 {
            pieces.push(Piece::Exact {
                count: start,
                digest: entries_digest(&previous[..start]),
                mutable: false,
            });
        }
        let mut exact = vec![];
        let flush = |pieces: &mut Vec<Piece>, exact: &mut Vec<&Entry>| {
            if !exact.is_empty() {
                pieces.push(Piece::Exact {
                    count: exact.len(),
                    digest: entries_digest(exact.iter()),
                    mutable: true,
                });
                exact.clear();
            }
        };
        for (i, entry) in previous.iter().enumerate().take(last + 1).skip(start) {
            if matches!(entry, Entry::Status(..)) {
                continue;
            }
            if i == last {
                flush(&mut pieces, &mut exact);
                pieces.push(Piece::Last(match entry {
                    Entry::Agent(..) => Last::Agent,
                    Entry::Detail(kind, ..) => Last::Detail(entries_digest([kind])),
                    Entry::Tool { id, .. } => Last::Tool(digest(id.as_bytes())),
                    _ => unreachable!("last agent part"),
                }));
            } else if let Entry::Tool { id, .. } = entry
                && !matches!(previous.get(i+1),Some(Entry::Result{id:done,..}) if done==id)
            {
                flush(&mut pieces, &mut exact);
                pieces.push(Piece::Pending(digest(id.as_bytes())));
            } else {
                exact.push(entry);
            }
        }
        Self(pieces)
    }
    pub(super) fn accepts(&self, current: &[Entry]) -> bool {
        let mut next = current.iter().peekable();
        for piece in &self.0 {
            match piece {
                Piece::Exact {
                    count,
                    digest,
                    mutable,
                } => {
                    let mut entries = vec![];
                    for _ in 0..*count {
                        if *mutable {
                            while matches!(next.peek(), Some(Entry::Status(..))) {
                                next.next();
                            }
                        }
                        let Some(entry) = next.next() else {
                            return false;
                        };
                        entries.push(entry);
                    }
                    if entries_digest(entries) != *digest {
                        return false;
                    }
                }
                Piece::Pending(id) => {
                    while matches!(next.peek(), Some(Entry::Status(..))) {
                        next.next();
                    }
                    let Some(Entry::Tool { id: other, .. }) = next.next() else {
                        return false;
                    };
                    if digest(other.as_bytes()) != *id {
                        return false;
                    }
                    if matches!(next.peek(),Some(Entry::Result{id:done,..}) if done==other) {
                        next.next();
                    }
                }
                Piece::Last(last) => {
                    while matches!(next.peek(), Some(Entry::Status(..))) {
                        next.next();
                    }
                    return match (last, next.next()) {
                        (Last::Agent, Some(Entry::Agent(..))) => true,
                        (Last::Detail(kind), Some(Entry::Detail(other, ..))) => {
                            *kind == entries_digest([other])
                        }
                        (Last::Tool(id), Some(Entry::Tool { id: other, .. })) => {
                            *id == digest(other.as_bytes())
                        }
                        _ => false,
                    };
                }
            }
        }
        true
    }
}
#[derive(Clone, Copy)]
pub(super) struct Checkpoint {
    pub offset: u64,
}
#[derive(Serialize, Deserialize)]
enum Fingerprint {
    Jsonl { offset: u64, digest: u64 },
    OpenCode(Continuity),
}
#[derive(Serialize, Deserialize)]
struct Record {
    version: u8,
    #[serde(default)]
    renderer: u8,
    generation: String,
    fingerprint: Fingerprint,
    #[serde(default)]
    checksum: String,
}
impl Record {
    fn seal(&self) -> String {
        digest(
            &serde_json::to_vec(&(
                self.version,
                self.renderer,
                &self.generation,
                &self.fingerprint,
            ))
            .expect("generation metadata serializes"),
        )
    }
}
pub(super) struct Store {
    root: PathBuf,
    path: PathBuf,
    _lock: File,
    record: Option<Record>,
}
const LIMIT: usize = 1024;
const VERSION: u8 = 3;
// Increment when transcript bytes map to different turn or part indices.
const RENDERER_VERSION: u8 = 2;
fn lock(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    crate::private_path(path, false)?;
    if !crate::lock_within(&file, Duration::from_secs(10)).map_err(io::Error::other)? {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "transcript generation busy",
        ));
    }
    Ok(file)
}
impl Store {
    pub(super) fn open(state: &Path, key: &str) -> io::Result<Self> {
        let root = state.join("transcript-generations");
        crate::private_dir(&root)?;
        let hash = digest(key.as_bytes());
        // Fixed shards cannot leave one orphan lock file per pruned transcript. Holding this
        // lock through parsing prevents concurrent readers from forking the same epoch.
        let shard = u8::from_str_radix(&hash[..2], 16).expect("SHA-256 is hexadecimal") % 64;
        let held = lock(&root.join(format!("{shard:02}.lock")))?;
        let path = root.join(format!("{hash}.json"));
        let record = (|| {
            let meta = fs::symlink_metadata(&path).ok()?;
            if !meta.is_file() || meta.permissions().mode() & 0o400 == 0 {
                return None;
            }
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)
                .ok()?;
            let record: Record = serde_json::from_reader(file).ok()?;
            (record.version == VERSION
                && record.renderer == RENDERER_VERSION
                && uuid::Uuid::parse_str(&record.generation).is_ok()
                && record.checksum == record.seal())
            .then_some(record)
        })();
        Ok(Self {
            root,
            path,
            _lock: held,
            record,
        })
    }
    pub(super) fn prepare(&self, read: &mut Read) {
        read.checkpoint = None;
        if let Some(record) = &self.record {
            if !read.generation.is_empty() && read.generation != record.generation {
                *read = Read {
                    windowed: read.windowed,
                    index_dir: read.index_dir.clone(),
                    reuse_only: read.reuse_only,
                    ..Read::default()
                };
            }
            if let Fingerprint::Jsonl { offset, .. } = record.fingerprint {
                if read.offset > offset {
                    *read = Read {
                        windowed: read.windowed,
                        index_dir: read.index_dir.clone(),
                        reuse_only: read.reuse_only,
                        ..Read::default()
                    };
                }
                read.checkpoint = Some(Checkpoint { offset });
            }
        } else {
            read.checkpoint = None;
        }
        read.verified = None;
    }
    pub(super) fn settle(self, read: &mut Read) -> io::Result<()> {
        let fingerprint = if read.file.is_some() {
            Fingerprint::Jsonl {
                offset: read.offset,
                digest: read.digest,
            }
        } else {
            Fingerprint::OpenCode(Continuity::new(&read.entries))
        };
        let kept = self
            .record
            .as_ref()
            .is_some_and(|r| match (&r.fingerprint, &fingerprint) {
                (Fingerprint::Jsonl { digest, .. }, Fingerprint::Jsonl { .. }) => {
                    read.verified.as_ref() == Some(digest)
                }
                (Fingerprint::OpenCode(previous), Fingerprint::OpenCode(_)) => {
                    previous.accepts(&read.entries)
                }
                _ => false,
            });
        let generation = if kept {
            self.record.as_ref().unwrap().generation.clone()
        } else {
            crate::id()
        };
        read.generation = generation.clone();
        let mut record = Record {
            version: VERSION,
            renderer: RENDERER_VERSION,
            generation,
            fingerprint,
            checksum: String::new(),
        };
        record.checksum = record.seal();
        let bytes = serde_json::to_vec(&record)?;
        let old = self
            .record
            .as_ref()
            .and_then(|r| serde_json::to_vec(r).ok());
        let _lock = lock(&self.root.join("prune.lock"))?;
        if old.as_deref() != Some(&bytes) || !self.path.exists() {
            crate::atomic::write(
                &self.path,
                &bytes,
                0o600,
                crate::atomic::Flush::FileAndFolder,
            )?;
            self.prune()?;
        } else if fs::metadata(&self.path)?
            .modified()?
            .elapsed()
            .unwrap_or_default()
            >= Duration::from_secs(3600)
        {
            File::open(&self.path)?.set_modified(SystemTime::now())?;
        }
        Ok(())
    }
    fn prune(&self) -> io::Result<()> {
        let mut records = fs::read_dir(&self.root)?
            .filter_map(Result::ok)
            .filter_map(|e| {
                let name = e.file_name();
                let name = name.to_str()?;
                let hash = name.strip_suffix(".json")?;
                if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return None;
                }
                let meta = e.metadata().ok()?;
                Some((meta.modified().ok()?, e.path()))
            })
            .collect::<Vec<_>>();
        records.sort_by_key(|r| r.0);
        let excess = records.len().saturating_sub(LIMIT);
        for (_, path) in records
            .into_iter()
            .filter(|r| r.1 != self.path)
            .take(excess)
        {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    #[test]
    fn renderer_changes_require_a_version_and_fixture_update() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/conversation-renderer.json"
        ))
        .unwrap();
        let mut entries = vec![];
        for record in fixture["records"].as_array().unwrap() {
            super::super::claude(record, "s", &mut entries);
        }
        let raws = super::super::turns(&entries);
        let (turns, _) = super::super::window(&raws, (0, 0), (raws.len(), 0), None);
        assert_eq!(
            json!({"renderer": RENDERER_VERSION, "turns": turns}),
            json!({"renderer": fixture["renderer"], "turns": fixture["turns"]}),
            "Rendering changed: bump RENDERER_VERSION and refresh the rendered fixture"
        );
    }
    fn jsonl(state: &Path, path: &Path, read: &mut Read) -> String {
        let epoch = Store::open(state, "jsonl-test").unwrap();
        epoch.prepare(read);
        read.update(path, &mut |v, _, out, mode| {
            super::super::claude_with_inputs(v, "s", out, mode)
        })
        .unwrap();
        epoch.settle(read).unwrap();
        read.generation.clone()
    }
    #[test]
    fn jsonl_epoch_survives_new_readers_and_incomplete_appends() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("source");
        let line = |text: &str| {
            format!(
                "{}\n",
                json!({"type":"user","sessionId":"s","message":{"role":"user","content":text}})
            )
        };
        let first = line("one");
        let second = line("two");
        fs::write(&file, format!("{first}{}", &second[..second.len() / 2])).unwrap();
        let mut cached = Read::default();
        let original = jsonl(temp.path(), &file, &mut cached);
        assert_eq!(jsonl(temp.path(), &file, &mut Read::default()), original);
        fs::write(&file, format!("{first}{second}")).unwrap();
        assert_eq!(jsonl(temp.path(), &file, &mut cached), original);
        assert_eq!(jsonl(temp.path(), &file, &mut Read::default()), original);
        let next = temp.path().join("renamed");
        fs::write(&next, format!("{first}{second}")).unwrap();
        fs::rename(&next, &file).unwrap();
        assert_eq!(jsonl(temp.path(), &file, &mut cached), original);
        fs::write(&file, format!("{}{second}", line("new"))).unwrap();
        let rewritten = jsonl(temp.path(), &file, &mut Read::default());
        assert_ne!(rewritten, original);
        assert_eq!(jsonl(temp.path(), &file, &mut cached), rewritten);
    }
    #[test]
    fn a_fresh_same_stat_prefix_rewrite_heals_on_a_new_reader() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("source");
        let content = |v| format!("{{\"v\":{v}}}\n{{\"padding\":\"{}\"}}\n", "x".repeat(128));
        fs::write(&file, content(1)).unwrap();
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        let mut read = Read::default();
        let original = jsonl(temp.path(), &file, &mut read);
        fs::write(&file, content(2)).unwrap();
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let rewritten = jsonl(temp.path(), &file, &mut Read::default());
        assert_ne!(rewritten, original);
        assert_eq!(jsonl(temp.path(), &file, &mut read), rewritten);
    }
    #[test]
    fn an_aged_same_stat_rewrite_rotates_for_new_and_live_tail_readers() {
        for cached in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let file = temp.path().join("source");
            fs::write(&file, "{\"v\":1}\n").unwrap();
            File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(3600))
                .unwrap();
            let modified = fs::metadata(&file).unwrap().modified().unwrap();
            let mut read = Read::default();
            let original = jsonl(temp.path(), &file, &mut read);
            fs::write(&file, "{\"v\":2}\n").unwrap();
            File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(modified)
                .unwrap();
            if !cached {
                read = Read::default();
            }
            let rewritten = jsonl(temp.path(), &file, &mut read);
            assert_ne!(rewritten, original);
            assert_eq!(jsonl(temp.path(), &file, &mut read), rewritten);
        }
    }
    #[test]
    fn a_new_reader_heals_a_prefix_rewrite_seen_by_a_live_reader() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("source");
        let content = |v| format!("{{\"v\":{v}}}\n{{\"padding\":\"{}\"}}\n", "x".repeat(128));
        fs::write(&file, content(1)).unwrap();
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        let mut live = Read::default();
        let original = jsonl(temp.path(), &file, &mut live);
        fs::write(&file, content(2)).unwrap();
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        // The native live reader checks its tail; a new reader verifies the whole prefix.
        assert_eq!(jsonl(temp.path(), &file, &mut live), original);
        let rewritten = jsonl(temp.path(), &file, &mut Read::default());
        assert_ne!(rewritten, original);
        assert_eq!(jsonl(temp.path(), &file, &mut live), rewritten);
    }
    #[test]
    fn a_renderer_version_change_rotates_once() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("source");
        fs::write(&file, "{}\n").unwrap();
        let original = jsonl(temp.path(), &file, &mut Read::default());
        let path = Store::open(temp.path(), "jsonl-test").unwrap().path.clone();
        let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["renderer"] = json!(RENDERER_VERSION + 1);
        let mut record: Record = serde_json::from_value(value).unwrap();
        record.checksum = record.seal();
        fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
        let changed = jsonl(temp.path(), &file, &mut Read::default());
        assert_ne!(changed, original);
        assert_eq!(jsonl(temp.path(), &file, &mut Read::default()), changed);
    }
    #[test]
    fn concurrent_readers_share_one_epoch() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("source");
        fs::write(&file, "{}\n").unwrap();
        let values = std::thread::scope(|scope| {
            (0..8)
                .map(|_| scope.spawn(|| jsonl(temp.path(), &file, &mut Read::default())))
                .collect::<Vec<_>>()
                .into_iter()
                .map(|t| t.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert!(values.iter().all(|g| g == &values[0]));
    }
    #[test]
    fn opencode_epoch_keeps_mutable_updates_across_new_readers() {
        let temp = tempfile::tempdir().unwrap();
        let row = |role: &str, part: Value| json!({"role":role,"time":1000,"part":part});
        let text = |text: &str| json!({"type":"text","text":text});
        let mut rows = vec![
            row("user", text("Question")),
            row("assistant", text("Earlier")),
            row(
                "assistant",
                json!({"type":"tool","callID":"t","tool":"read","state":{"status":"running","input":{}}}),
            ),
            row("assistant", text("Streaming")),
        ];
        let read = |rows: &[Value]| {
            let epoch = Store::open(temp.path(), "opencode-test").unwrap();
            let mut read = Read::default();
            epoch.prepare(&mut read);
            read.opencode(
                "revision",
                &rows
                    .iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
            epoch.settle(&mut read).unwrap();
            read.generation
        };
        let original = read(&rows);
        assert_eq!(read(&rows), original);
        rows[2]["part"]["state"]["input"] = json!({"path":"sample"});
        assert_eq!(read(&rows), original);
        rows[2]["part"]["state"]["status"] = json!("completed");
        rows[2]["part"]["state"]["output"] = json!("done");
        assert_eq!(read(&rows), original);
        rows[3]["part"]["text"] = json!("Streaming continued");
        assert_eq!(read(&rows), original);
        rows[1]["part"]["text"] = json!("Rewritten history");
        let rewritten = read(&rows);
        assert_ne!(rewritten, original);
        assert_eq!(read(&rows), rewritten);
    }
    #[test]
    fn a_record_pruned_during_an_active_read_is_restored_without_rotating() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("source");
        fs::write(&file, "{}\n").unwrap();
        let mut read = Read::default();
        let original = jsonl(temp.path(), &file, &mut read);
        let epoch = Store::open(temp.path(), "jsonl-test").unwrap();
        epoch.prepare(&mut read);
        read.update(&file, &mut |_, _, _, _| {}).unwrap();
        fs::remove_file(&epoch.path).unwrap();
        epoch.settle(&mut read).unwrap();
        assert_eq!(read.generation, original);
        assert_eq!(jsonl(temp.path(), &file, &mut Read::default()), original);
    }
    #[test]
    fn new_readers_hash_prefixes_and_cached_appends_hash_only_new_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("source");
        let line = |text: &str| {
            format!(
                "{}\n",
                json!({"type":"user","sessionId":"s","message":{"role":"user","content":text}})
            )
        };
        let first = line("one");
        let second = line("two");
        fs::write(&file, &first).unwrap();
        let mut read = Read::default();
        let original = jsonl(temp.path(), &file, &mut read);
        assert_eq!(read.hashed_bytes, first.len() as u64);
        let mut next = Read::default();
        assert_eq!(jsonl(temp.path(), &file, &mut next), original);
        assert_eq!(next.hashed_bytes, first.len() as u64);
        let mut writer = OpenOptions::new().append(true).open(&file).unwrap();
        std::io::Write::write_all(&mut writer, second.as_bytes()).unwrap();
        assert_eq!(jsonl(temp.path(), &file, &mut next), original);
        assert_eq!(next.hashed_bytes, (first.len() + second.len()) as u64);
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(modified + Duration::from_secs(1))
            .unwrap();
        assert_eq!(jsonl(temp.path(), &file, &mut next), original);
        assert_eq!(next.hashed_bytes, (first.len() + second.len()) as u64);
    }
    #[test]
    fn record_digest_survives_different_read_chunk_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("source");
        let line = |text: &str| {
            format!(
                "{}\n",
                json!({"type":"user","sessionId":"s","message":{"role":"user","content":text}})
            )
        };
        fs::write(&file, line("one")).unwrap();
        let mut read = Read::default();
        let original = jsonl(temp.path(), &file, &mut read);
        let mut writer = OpenOptions::new().append(true).open(&file).unwrap();
        std::io::Write::write_all(&mut writer, line(&"x".repeat(2 * 1024 * 1024)).as_bytes())
            .unwrap();
        assert_eq!(jsonl(temp.path(), &file, &mut read), original);
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(modified + Duration::from_secs(1))
            .unwrap();
        assert_eq!(jsonl(temp.path(), &file, &mut Read::default()), original);
    }
}
