//! Replacing a file whole. The new bytes go to a temp beside the file (the rename needs the same
//! filesystem), complete, and are renamed over it: a reader sees the old file or the new one,
//! never half. The temp is `.<name>.<id>.pctl-tmp`: a dotfile with an extension no list, scan or
//! search of a folder matches, and one `sweep` can tell from a person's file after a crash. The
//! 14 helpers this one replaced each made their own temp name; what an older build left behind is
//! hidden only where that helper wrote it (`hidden_in`, the tell queue) and goes with the sweep of
//! the state (`is_old_temp`), never by a name alone in a person's folder.
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

const SUFFIX: &str = ".pctl-tmp";
/// A temp lives for the length of one write; one this old was left by a crash.
const STALE: Duration = Duration::from_secs(600);
/// A folder is searched for its file's old temps at most this often, per process.
const SIBLINGS_EVERY: Duration = Duration::from_secs(300);

#[cfg(test)]
thread_local!(static NONCE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) });

fn nonce() -> String {
    #[cfg(test)]
    if let Some(n) = NONCE.with(|n| n.borrow().clone()) {
        return n;
    }
    crate::id()[..8].to_string()
}

pub(crate) fn temp_of(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(".{name}.{}{SUFFIX}", nonce()))
}

/// Whether a file name is a temp of `write`.
pub(crate) fn is_temp(name: &str) -> bool {
    name.len() > SUFFIX.len() + 1 && name.starts_with('.') && name.ends_with(SUFFIX)
}

/// Whether `name` in `dir` is not for a person's eyes: a temp of `write`, or the exact name an
/// older build gave the temp of a notes file, in the folder it wrote it (`AGENTS.docs`, its
/// `history`). A person's `build.tmp` is a file like any other.
pub(crate) fn hidden_in(dir: &Path, name: &str) -> bool {
    let folder = |p: &Path| p.file_name().is_some_and(|n| n == "AGENTS.docs");
    let notes_place =
        folder(dir) || (dir.ends_with("AGENTS.docs/history") && dir.parent().is_some_and(folder));
    let old_notes = name.rsplit_once('.').is_some_and(|(stem, ext)| {
        (stem == "notes" || stem.ends_with("_notes"))
            && ext
                .strip_prefix("tmp")
                .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
    });
    is_temp(name) || (notes_place && old_notes)
}

/// Whether a name in the state is a temp of `write` or of an older helper (`n.tmp`, `n.tmp<pid>`,
/// `n.tmp-<pid>`, `n.json.pctl-tmp`, `machine-id.<uuid>`). The state is ours, so the shapes alone
/// decide there; nothing else may use this.
pub(crate) fn is_old_temp(name: &str) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    is_temp(name)
        || (!stem.is_empty()
            && (ext == "tmp"
                || ext
                    .strip_prefix("tmp")
                    .is_some_and(|r| digits(r.trim_start_matches('-')))
                || name.ends_with(".json.pctl-tmp")))
        || (stem == "machine-id" && ext.len() == 36)
}

/// What a write flushes to disk before it returns, for a record that must survive a power cut.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Flush {
    /// Nothing: a crash may keep the old file.
    No,
    /// The file's bytes before the rename.
    File,
    /// The file, and the folder after the rename so the new name is kept too.
    FileAndFolder,
}

/// `bytes` become the whole of `path`, with `mode`.
pub(crate) fn write(path: &Path, bytes: &[u8], mode: u32, flush: Flush) -> io::Result<()> {
    put(path, bytes, mode, false, flush, || Ok(()))
}

/// Keep the file's mode (0600 when new), then check the caller's snapshot just before publishing.
pub(crate) fn replace(
    path: &Path,
    bytes: &[u8],
    flush: Flush,
    check: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let mode = fs::metadata(path).map_or(0o600, |m| m.permissions().mode() & 0o7777);
    put(path, bytes, mode, true, flush, check)
}

fn put(
    path: &Path,
    bytes: &[u8],
    mode: u32,
    exact: bool,
    flush: Flush,
    check: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let tmp = temp_of(path);
    // `create_new`: a name or link already at the temp's place fails the write, which then leaves it
    // alone (it is not ours to remove) and writes nothing through it.
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)?;
    let done = (|| {
        if exact {
            f.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        f.write_all(bytes)?;
        if flush != Flush::No {
            f.sync_all()?;
        }
        check()?;
        fs::rename(&tmp, path)?;
        if flush == Flush::FileAndFolder {
            let dir = path.parent().filter(|d| !d.as_os_str().is_empty());
            File::open(dir.unwrap_or(Path::new(".")))?.sync_all()?;
        }
        Ok(())
    })();
    if done.is_err() {
        let _ = fs::remove_file(&tmp);
    } else if let (Some(dir), Some(name)) = (path.parent(), path.file_name()) {
        clear_siblings(dir, &name.to_string_lossy());
    }
    done
}

/// This file's own old leftovers beside it, for the folders of a person, which the sweep at start
/// does not know. Once per folder per few minutes: a write must not read its folder every time.
fn clear_siblings(dir: &Path, name: &str) {
    static LAST: Mutex<Option<HashMap<PathBuf, Instant>>> = Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let last = last.get_or_insert_with(HashMap::new);
        if last.get(dir).is_some_and(|t| t.elapsed() < SIBLINGS_EVERY) {
            return;
        }
        last.insert(dir.to_path_buf(), Instant::now());
    }
    let own = format!(".{name}.");
    sweep_where(dir, 0, STALE, &|n| is_temp(n) && n.starts_with(&own));
}

/// A new file with `bytes`, only if `path` is not there yet; of two processes that make it at once
/// the first stays and the other leaves it. The bytes are whole from the first moment (a temp is
/// linked in), so a reader never sees half. Whether this call made it is not said.
pub(crate) fn create_once(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let tmp = temp_of(path);
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)?;
    let linked = f.write_all(bytes).and_then(|()| fs::hard_link(&tmp, path));
    drop(f);
    let _ = fs::remove_file(&tmp);
    match linked {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}

/// Remove the temps a crash left under `dir` (down to `depth` folders; links are not followed).
/// Returns how many went.
pub(crate) fn sweep(dir: &Path, depth: usize) -> usize {
    sweep_where(dir, depth, STALE, &is_old_temp)
}

/// Shown copies and reports are not ours to judge by name.
const LEFT_ALONE: [&str; 2] = ["docs", "reports"];

fn sweep_where(dir: &Path, depth: usize, older: Duration, is_ours: &dyn Fn(&str) -> bool) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut gone = 0;
    for e in entries.flatten() {
        let Ok(kind) = e.file_type() else { continue };
        if kind.is_dir() {
            if depth > 0 && !LEFT_ALONE.iter().any(|n| e.file_name() == *n) {
                gone += sweep_where(&e.path(), depth - 1, older, is_ours);
            }
        } else if kind.is_file()
            && is_ours(&e.file_name().to_string_lossy())
            && e.metadata().and_then(|m| m.modified()).is_ok_and(|t| {
                SystemTime::now()
                    .duration_since(t)
                    .is_ok_and(|age| age >= older)
            })
            && fs::remove_file(e.path()).is_ok()
        {
            gone += 1;
        }
    }
    gone
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn a_publish_check_can_preserve_an_edit_made_while_the_new_bytes_were_staged() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("settings.json");
        fs::write(&path, "old").unwrap();
        let result = replace(&path, b"proposed", Flush::No, || {
            let temp = fs::read_dir(d.path())
                .unwrap()
                .flatten()
                .find(|e| is_temp(&e.file_name().to_string_lossy()))
                .unwrap();
            assert_eq!(fs::read(temp.path()).unwrap(), b"proposed");
            fs::write(&path, "edited")?;
            Err(io::Error::other("settings changed"))
        });
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "edited");
        assert_eq!(names(d.path()), ["settings.json"]);
    }

    #[test]
    fn a_write_replaces_the_file_whole_with_the_mode_and_leaves_no_temp() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("r.json");
        fs::write(&f, "old, and longer than the new").unwrap();
        for flush in [Flush::No, Flush::File, Flush::FileAndFolder] {
            write(&f, b"new", 0o600, flush).unwrap();
            assert_eq!(fs::read_to_string(&f).unwrap(), "new");
            assert_eq!(
                fs::metadata(&f).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(names(d.path()), ["r.json"]);
        }
    }

    #[test]
    fn a_failed_write_leaves_neither_a_temp_nor_a_changed_file() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("r.json");
        fs::write(&f, "old").unwrap();
        fs::create_dir(d.path().join("sub")).unwrap();
        // The rename of a file over a folder fails after the temp was written.
        assert!(write(&d.path().join("sub"), b"new", 0o600, Flush::No).is_err());
        assert_eq!(names(d.path()), ["r.json", "sub"]);
        assert_eq!(fs::read_to_string(&f).unwrap(), "old");
    }

    #[test]
    fn a_temp_is_a_dotfile_with_an_extension_nothing_lists_and_is_told_apart() {
        let t = temp_of(Path::new("/s/tell/queue/w/1.json"));
        let name = t.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with(".1.json.") && name.ends_with(".pctl-tmp"),
            "{name}"
        );
        assert!(is_temp(&name) && t.extension().is_some_and(|x| x != "json" && x != "md"));
        assert!(
            !is_temp("1.json")
                && !is_temp(".gitignore")
                && !is_temp("notes.md")
                && !is_temp("a.png")
        );
        // What the older helpers made, as the state knows them.
        for old in [
            "notes.tmp123",
            "1.tmp",
            "x.json.tmp123",
            "machines.tmp-99",
            "key.png.tmp",
            "hook-status.2b8c.tmp",
            ".ab12.tmp",
            "settings.json.pctl-tmp",
            "machine-id.2b8c1f20-3c1d-4d6e-8f4a-5b6c7d8e9f01",
        ] {
            assert!(is_old_temp(old), "{old}");
        }
        assert!(
            !is_old_temp("tmp")
                && !is_old_temp(".tmp")
                && !is_old_temp("a.tmpl")
                && !is_old_temp("machine-id")
        );
        // Only the writer's own shape is a temp by its name.
        assert!(!is_temp("notes.tmp123") && !is_temp("1.tmp") && !is_temp(".pctl-tmp"));
        assert_ne!(temp_of(Path::new("/s/a")), temp_of(Path::new("/s/a")));
    }

    #[test]
    fn the_sweep_removes_old_temps_at_any_depth_and_nothing_else() {
        let d = tempfile::tempdir().unwrap();
        let deep = d.path().join("tell/queue/w");
        fs::create_dir_all(&deep).unwrap();
        let (old, deeper) = (
            temp_of(&d.path().join("a.json")),
            temp_of(&deep.join("1.json")),
        );
        for p in [&old, &deeper, &d.path().join("a.json"), &deep.join(".keep")] {
            fs::write(p, "x").unwrap();
        }
        let fresh = temp_of(&d.path().join("b.json"));
        fs::write(&fresh, "x").unwrap();
        assert_eq!(sweep_where(d.path(), 4, Duration::ZERO, &is_old_temp), 3);
        assert_eq!(names(d.path()), ["a.json", "tell"]);
        assert_eq!(names(&deep), [".keep"]);
        // A temp being written now is not stale.
        fs::write(&fresh, "x").unwrap();
        assert_eq!(sweep(d.path(), 4), 0);
        assert!(fresh.exists());
        // Past the depth is left alone.
        fs::write(&deeper, "x").unwrap();
        assert_eq!(sweep_where(d.path(), 1, Duration::ZERO, &is_old_temp), 1);
        assert!(deeper.exists());
    }

    #[test]
    fn a_write_clears_its_own_old_leftovers_beside_it_and_no_other_files() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("notes.md");
        let (mine, other) = (temp_of(&f), temp_of(&d.path().join("other.md")));
        for p in [&mine, &other] {
            fs::write(p, "x").unwrap();
            // Ten minutes and a bit ago.
            let at = SystemTime::now() - STALE - Duration::from_secs(5);
            fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(at)
                .unwrap();
        }
        let fresh = d.path().join(".notes.md.ffffffff.pctl-tmp");
        fs::write(&fresh, "x").unwrap();
        write(&f, b"n", 0o644, Flush::No).unwrap();
        assert!(!mine.exists() && fresh.exists() && other.exists() && f.exists());
    }

    /// Plant a link at the exact place the next temp will be, and the file it points to.
    fn plant_link(dir: &Path, target: &Path, name: &str) -> PathBuf {
        NONCE.with(|n| *n.borrow_mut() = Some("deadbeef".into()));
        let at = temp_of(&dir.join(name));
        std::os::unix::fs::symlink(target, &at).unwrap();
        at
    }

    #[test]
    fn a_link_at_the_temps_place_fails_the_write_and_is_not_written_through() {
        let d = tempfile::tempdir().unwrap();
        let outside = d.path().join("outside");
        fs::write(&outside, "mine").unwrap();
        let home = d.path().join("home");
        fs::create_dir(&home).unwrap();
        let f = home.join("r.json");
        fs::write(&f, "old").unwrap();
        let link = plant_link(&home, &outside, "r.json");
        assert!(write(&f, b"new", 0o600, Flush::No).is_err());
        assert!(replace(&f, b"new", Flush::No, || Ok(())).is_err());
        let id_link = plant_link(&home, &outside, "id");
        assert!(create_once(&home.join("id"), b"new", 0o600).is_err());
        assert!(!home.join("id").exists() && id_link.symlink_metadata().is_ok());
        NONCE.with(|n| *n.borrow_mut() = None);
        assert_eq!(fs::read_to_string(&outside).unwrap(), "mine");
        assert_eq!(fs::read_to_string(&f).unwrap(), "old");
        assert!(
            link.symlink_metadata().is_ok(),
            "what was planted is not ours to remove"
        );
        // Without the plant, the same write goes through.
        fs::remove_file(&link).unwrap();
        write(&f, b"new", 0o600, Flush::No).unwrap();
        assert_eq!(fs::read_to_string(&f).unwrap(), "new");
    }

    #[test]
    fn the_sweep_removes_a_temp_link_itself_never_what_it_points_to_or_a_linked_folder() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let outside = d.path().join("outside");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir(&outside).unwrap();
        let (file, kept) = (
            outside.join("data"),
            outside.join(temp_of(Path::new("x")).file_name().unwrap()),
        );
        fs::write(&file, "mine").unwrap();
        fs::write(&kept, "mine").unwrap();
        let old = SystemTime::now() - STALE - Duration::from_secs(5);
        for p in [&file, &kept] {
            fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        let link = temp_of(&home.join("a.json"));
        std::os::unix::fs::symlink(&file, &link).unwrap();
        std::os::unix::fs::symlink(&outside, home.join("dir")).unwrap();
        assert_eq!(sweep(&home, 4), 0, "a link is not a file of ours to judge");
        assert!(link.symlink_metadata().is_ok() && file.exists() && kept.exists());
    }

    #[test]
    fn person_facing_scans_hide_a_temp_and_the_old_notes_temp_only_where_it_was_made() {
        let d = tempfile::tempdir().unwrap();
        let docs = d.path().join("AGENTS.docs");
        let history = docs.join("history");
        let t = temp_of(&d.path().join("a.md"))
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        for dir in [d.path(), &docs, &history] {
            assert!(hidden_in(dir, &t));
            // A person's own files and folders stay.
            for name in [
                "build.tmp",
                "cache.tmp1",
                "notes.md",
                "x.tmp-1",
                "notes.pctl-tmp",
            ] {
                assert!(!hidden_in(dir, name), "{name}");
            }
        }
        for (dir, name, hidden) in [
            (&docs, "notes.tmp123", true),
            (&history, "2026-10_notes.tmp9", true),
            (&docs, "notes.tmp", false),
            (&docs, "notes.tmp12x", false),
            (&d.path().to_path_buf(), "notes.tmp123", false),
            (
                &history.parent().unwrap().parent().unwrap().to_path_buf(),
                "2026-10_notes.tmp9",
                false,
            ),
        ] {
            assert_eq!(hidden_in(dir, name), hidden, "{name} in {}", dir.display());
        }
        // history elsewhere is just a folder.
        assert!(!hidden_in(&d.path().join("history"), "2026-10_notes.tmp9"));
    }

    #[test]
    fn a_folder_is_searched_for_old_temps_once_in_a_while_not_at_every_write() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("r.json");
        let old = SystemTime::now() - STALE - Duration::from_secs(5);
        let leftover = |n: &str| {
            let p = d.path().join(format!(".r.json.{n}.pctl-tmp"));
            fs::write(&p, "x").unwrap();
            fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(old)
                .unwrap();
            p
        };
        let (first, second) = (leftover("00000001"), leftover("00000002"));
        write(&f, b"1", 0o600, Flush::No).unwrap();
        assert!(
            !first.exists() && !second.exists(),
            "the first write clears them"
        );
        let third = leftover("00000003");
        write(&f, b"2", 0o600, Flush::No).unwrap();
        assert!(
            third.exists(),
            "the next one does not read the folder again"
        );
    }
}
