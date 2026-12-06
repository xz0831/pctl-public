//! Private, replaceable memory excerpts for a session's one start packet.
use crate::{
    find::{self, Hit, Source},
    notes,
};
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::path::Path;

const MAX_LINES: usize = 12;
const MAX_BYTES: usize = 8 * 1024;
pub(crate) struct Selection {
    body: String,
    pub note: Option<String>,
}
fn render(hits: &[Hit]) -> String {
    let mut out = String::new();
    for h in hits
        .iter()
        .filter(|h| h.source == Source::Memory)
        .take(MAX_LINES)
    {
        let Some(line) = h.line.filter(|line| *line > 0) else {
            continue;
        };
        if h.path.chars().any(char::is_control) {
            continue;
        }
        let text: String = h
            .snippet
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let number = line.to_string();
        let bytes = h
            .path
            .len()
            .saturating_add(number.len())
            .saturating_add(text.len())
            .saturating_add(4);
        if out.len().saturating_add(bytes) > MAX_BYTES {
            break;
        }
        out.push_str(&format!("{}:{number}: {text}\n", h.path));
    }
    out
}
impl Selection {
    /// The lines a start packet carries: the same sources and order as `pctl recall` (the project's
    /// notes and STATE under `root`, then the shared memory), without transcripts.
    pub fn select(config: &str, home: &Path, query: &str, root: &Path) -> Result<Self> {
        ensure!(
            !find::words(&[query.into()]).is_empty(),
            "--memory needs search words"
        );
        let quoted = serde_json::to_string(query)?;
        let mut found = notes::project_lines(root, &find::words(&[query.into()]));
        let memory = find::memory_only(config, home, query);
        if memory.is_err() && found.is_empty() {
            return Ok(Self {
                body: String::new(),
                note: Some(format!("memory: folder missing or unreadable for {quoted}")),
            });
        }
        found.extend(
            memory
                .unwrap_or_default()
                .into_iter()
                .map(|h| notes::Found {
                    path: h.path,
                    line: h.line.unwrap_or(0),
                    when: h.when.unwrap_or(0),
                    source: "memory",
                    text: h.snippet,
                }),
        );
        notes::order(&mut found);
        // The packet writes every line as memory, whichever file it came from.
        let hits: Vec<Hit> = found
            .into_iter()
            .map(|f| Hit {
                source: Source::Memory,
                path: f.path,
                line: Some(f.line),
                when: Some(f.when),
                session: None,
                conversation: None,
                role: None,
                snippet: f.text,
            })
            .collect();
        let body = render(&hits);
        let note = if hits.is_empty() {
            Some(format!("memory: no lines for {quoted}"))
        } else if body.is_empty() {
            Some(format!("memory: no lines fit packet limits for {quoted}"))
        } else {
            None
        };
        Ok(Self { body, note })
    }
    pub fn write(&self, state: &Path, name: &str) -> Result<Option<String>> {
        if self.body.is_empty() {
            return Ok(None);
        }
        let dir = state.join("packets");
        crate::private_dir(&dir)?;
        // A reserved suffix also separates hashed names from literal names on case-folding filesystems.
        let filename = if name.len() <= 240
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b))
        {
            name.to_string()
        } else {
            format!("session-{:x}.memory", Sha256::digest(name.as_bytes()))
        };
        let path = dir.join(format!("{filename}.md"));
        let text = path
            .to_str()
            .filter(|s| !s.chars().any(char::is_control))
            .ok_or_else(|| anyhow::anyhow!("packet path must be UTF-8 without control characters"))?
            .to_string();
        crate::atomic::write(
            &path,
            self.body.as_bytes(),
            0o600,
            crate::atomic::Flush::FileAndFolder,
        )?;
        Ok(Some(text))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{self, File},
        os::unix::fs::PermissionsExt,
        path::PathBuf,
    };
    fn hit(i: usize, path: String, snippet: String) -> Hit {
        Hit {
            source: Source::Memory,
            path,
            line: Some(i),
            when: Some(i as u64),
            session: None,
            conversation: None,
            role: None,
            snippet,
        }
    }
    #[test]
    fn sources_line_count_bytes_and_controls() {
        let mut unrelated = hit(1, "conversation.jsonl".into(), "not memory".into());
        unrelated.source = Source::Transcript;
        assert!(render(&[unrelated]).is_empty());
        let h = hit(7, "/home/user/notes.md".into(), "chosen line".into());
        assert_eq!(render(&[h]), "/home/user/notes.md:7: chosen line\n");
        let many: Vec<_> = (1..=50)
            .map(|i| hit(i, "topic.md".into(), "context".into()))
            .collect();
        assert_eq!(render(&many).lines().count(), MAX_LINES);
        let wide: Vec<_> = (1..=50)
            .map(|i| hit(i, "x".repeat(700), "글".repeat(160)))
            .collect();
        assert!(render(&wide).len() <= MAX_BYTES && render(&wide).lines().count() < MAX_LINES);
        assert!(render(&[hit(1, "x".repeat(MAX_BYTES), "text".into())]).is_empty());
        assert_eq!(
            render(&[hit(1, "topic.md".into(), "first\nsecond".into())]),
            "topic.md:1: first second\n"
        );
    }
    #[test]
    fn selection_missing_empty_and_newest_first() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("agent-memory");
        let missing = Selection::select("", d.path(), "needle", d.path()).unwrap();
        assert!(missing.note.unwrap().contains("missing or unreadable"));
        fs::create_dir(&dir).unwrap();
        let empty = Selection::select("", d.path(), "no match", d.path()).unwrap();
        assert_eq!(
            empty.note.as_deref(),
            Some("memory: no lines for \"no match\"")
        );
        assert!(empty.write(d.path(), "worker").unwrap().is_none());
        assert!(!d.path().join("packets").exists());
        fs::write(dir.join("topic.md"), "needle context\n").unwrap();
        let selected = Selection::select("", d.path(), "needle", d.path()).unwrap();
        assert!(selected.body.ends_with("topic.md:1: needle context\n"));
        assert!(selected.note.is_none());
        let newer = dir.join("newer.md");
        fs::write(&newer, "needle newer context\n").unwrap();
        File::open(dir.join("topic.md"))
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH))
            .unwrap();
        let selected = Selection::select("", d.path(), "needle", d.path()).unwrap();
        assert!(
            selected
                .body
                .lines()
                .next()
                .unwrap()
                .contains("newer.md:1:")
        );
        let note = Selection::select("", d.path(), "absent \"quoted\"\nwords", d.path())
            .unwrap()
            .note
            .unwrap();
        assert_eq!(note.lines().count(), 1);
        assert!(Selection::select("", d.path(), "   ", d.path()).is_err());
    }
    #[test]
    fn private_atomic_replacement_and_safe_filenames() {
        let d = tempfile::tempdir().unwrap();
        let first = Selection {
            body: "first\n".into(),
            note: None,
        };
        let path = first.write(d.path(), "proj-worker").unwrap().unwrap();
        let mut old = File::open(&path).unwrap();
        let second = Selection {
            body: "second\n".into(),
            note: None,
        };
        assert_eq!(
            second.write(d.path(), "proj-worker").unwrap().as_deref(),
            Some(path.as_str())
        );
        use std::io::Read;
        let mut text = String::new();
        old.read_to_string(&mut text).unwrap();
        assert_eq!(text, "first\n");
        assert_eq!(fs::read_to_string(&path).unwrap(), "second\n");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(d.path().join("packets"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let upper = first.write(d.path(), "PROJ-WORKER").unwrap().unwrap();
        assert!(!upper.eq_ignore_ascii_case(&path));
        assert_eq!(fs::read_to_string(&path).unwrap(), "second\n");
        let odd = first.write(d.path(), "../escape").unwrap().unwrap();
        let stem = Path::new(&odd).file_stem().unwrap().to_str().unwrap();
        let literal_alias = second.write(d.path(), stem).unwrap().unwrap();
        assert_ne!(odd, literal_alias);
        for name in ["../escape".into(), "x".repeat(256)] {
            let p = PathBuf::from(first.write(d.path(), &name).unwrap().unwrap());
            assert_eq!(p.parent(), Some(d.path().join("packets").as_path()));
            assert!(p.file_name().unwrap().len() < 255);
        }
        let outside = d.path().join("outside.md");
        fs::write(&outside, "untouched").unwrap();
        fs::rename(&path, d.path().join("old-packet.md")).unwrap();
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        first.write(d.path(), "proj-worker").unwrap();
        assert_eq!(fs::read_to_string(&outside).unwrap(), "untouched");
        fs::rename(d.path().join("packets"), d.path().join("old-packets")).unwrap();
        let other = d.path().join("other");
        fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&other, d.path().join("packets")).unwrap();
        assert!(first.write(d.path(), "proj-worker").is_err());
        assert_eq!(fs::read_dir(other).unwrap().count(), 0);
    }
}
