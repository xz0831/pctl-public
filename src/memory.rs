//! Read-only, bounded memory snapshots shared by the app, bridge and mobile.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

// Registry names cannot contain controls; the view cannot collide with a real project.
pub const PROJECT: &str = "\0memory";
pub const MAX_FILES: usize = 256;
pub const MAX_DEPTH: usize = 8;
pub const MAX_FILE: u64 = 256 * 1024;
const MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub path: String,
    pub name: String,
    pub depth: usize,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Link {
    pub name: String,
    pub path: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Change {
    pub time: String,
    pub subject: String,
    pub files: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct View {
    pub path: String,
    pub title: String,
    pub text: String,
    pub files: Vec<Entry>,
    pub links: Vec<Link>,
    pub recent: Option<Vec<Change>>,
    pub truncated: bool,
}
fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(400).collect()
}
pub fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}
fn read_allowed(root: &Path, file: &Path, home: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(file).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return None;
    }
    let canonical = fs::canonicalize(file).ok()?;
    if !canonical.starts_with(root) {
        return None;
    }
    let allowed = |p: &Path| p.starts_with(root);
    let mut ask = |_: &mdv::threads::AskRequest| {
        mdv::threads::AskOutcome::Failed("Memory is read-only".into())
    };
    let mut ctx = mdweb::Ctx {
        home,
        base: None,
        frame_ancestors: &[],
        allowed: &allowed,
        doc: None,
        converter: None,
        recipient: None,
        ask: &mut ask,
    };
    let url = format!("/api/raw?p={}", encode(&canonical.to_string_lossy()));
    let reply = mdweb::handle(
        &mdweb::Req {
            method: "GET",
            url: &url,
            headers: &[],
            body: &[],
        },
        &mut ctx,
    )?;
    if reply.status != 200 || reply.body.len() > MAX_FILE as usize {
        return None;
    }
    String::from_utf8(reply.body).ok()
}
#[derive(Default)]
struct Budget {
    bytes: usize,
    visited: usize,
    truncated: bool,
}
fn scan(
    root: &Path,
    folder: &Path,
    home: &Path,
    depth: usize,
    files: &mut BTreeMap<String, String>,
    budget: &mut Budget,
) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    let mut entries: Vec<_> = entries.take(MAX_FILES * 4 + 1).flatten().collect();
    if entries.len() > MAX_FILES * 4 {
        budget.truncated = true;
        entries.truncate(MAX_FILES * 4);
    }
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        budget.visited += 1;
        if budget.visited > MAX_FILES * 4 || files.len() >= MAX_FILES || budget.bytes >= MAX_BYTES {
            budget.truncated = true;
            break;
        }
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path
            .strip_prefix(root)
            .ok()
            .and_then(Path::to_str)
            .is_none_or(|p| p.len() > 4096 || p.chars().any(char::is_control))
        {
            continue;
        }
        if crate::docs::denied(&path, home) {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if depth < MAX_DEPTH {
                scan(root, &path, home, depth + 1, files, budget);
            } else {
                budget.truncated = true;
            }
        } else if kind.is_file()
            && path
                .extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("md"))
        {
            if path
                .strip_prefix(root)
                .ok()
                .is_some_and(|p| files.contains_key(p.to_string_lossy().as_ref()))
            {
                continue;
            }
            if let Some(text) = read_allowed(root, &path, home) {
                if text.len() > MAX_BYTES.saturating_sub(budget.bytes) {
                    budget.truncated = true;
                    continue;
                }
                if let Ok(rel) = path.strip_prefix(root) {
                    budget.bytes += text.len();
                    files.insert(rel.to_string_lossy().into_owned(), text);
                }
            } else if fs::metadata(&path).is_ok_and(|m| m.len() > MAX_FILE) {
                budget.truncated = true;
            }
        }
    }
}
fn name(path: &str, text: &str) -> String {
    if text.starts_with("---\n") || text.starts_with("---\r\n") {
        for line in text.lines().skip(1) {
            if line.trim() == "---" {
                break;
            }
            if let Some(value) = line.strip_prefix("name:") {
                let n = clean(value.trim().trim_matches(['\'', '"']));
                if !n.is_empty() {
                    return n;
                }
            }
        }
    }
    Path::new(path)
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}
fn links(text: &str, files: &[Entry]) -> (Vec<Link>, bool) {
    let mut aliases: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for file in files {
        let stem = Path::new(&file.path)
            .with_extension("")
            .to_string_lossy()
            .into_owned();
        let short = Path::new(&file.path)
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy();
        for key in [
            file.name.to_lowercase(),
            stem.to_lowercase(),
            short.to_lowercase(),
        ] {
            let targets = aliases.entry(key).or_default();
            if !targets.contains(&file.path.as_str()) {
                targets.push(&file.path);
            }
        }
    }
    let mut out = vec![];
    let mut rest = text;
    while let Some(start) = rest.find("[[") {
        rest = &rest[start + 2..];
        let Some(end) = rest.find("]]") else {
            break;
        };
        let label = &rest[..end];
        rest = &rest[end + 2..];
        if label.chars().count() > 400 || label.chars().any(char::is_control) {
            continue;
        }
        if let Some(targets) = aliases
            .get(&label.trim().to_lowercase())
            .filter(|v| v.len() == 1)
            && !out.iter().any(|l: &Link| l.name == label)
        {
            if out.len() == MAX_FILES {
                return (out, true);
            }
            out.push(Link {
                name: label.into(),
                path: targets[0].into(),
            });
        }
    }
    (out, false)
}
impl View {
    pub fn overview_text(&self) -> String {
        let mut text = self.text.clone();
        if self.path == "MEMORY.md" {
            text.push_str("\n\n## Files\n\n");
            for f in &self.files {
                text.push_str(&format!("{}- {}\n", "  ".repeat(f.depth), f.path));
            }
            if self.truncated {
                text.push_str("\nSome entries were omitted by the size, depth or count limits.\n");
            }
            if let Some(changes) = &self.recent {
                text.push_str("\n## Recent changes (14 days)\n\n");
                for c in changes {
                    text.push_str(&format!(
                        "- {} · {} · {}\n",
                        c.time,
                        c.subject,
                        c.files.join(", ")
                    ));
                }
                if changes.is_empty() {
                    text.push_str("No recent changes to readable Markdown files.\n");
                }
            }
        }
        text
    }
}
pub fn view(root: &Path, home: &Path, selected: Option<&str>) -> Result<View> {
    let root = fs::canonicalize(root).context("Memory folder is unavailable")?;
    ensure!(
        !crate::docs::denied(&root, home),
        "Memory folder is private"
    );
    let mut contents = BTreeMap::new();
    let mut budget = Budget::default();
    // Keep the entry point even when the tree cap is reached.
    if let Some(text) = read_allowed(&root, &root.join("MEMORY.md"), home) {
        budget.bytes += text.len();
        contents.insert("MEMORY.md".into(), text);
    }
    scan(&root, &root, home, 0, &mut contents, &mut budget);
    let files: Vec<_> = contents
        .iter()
        .map(|(path, text)| Entry {
            path: path.clone(),
            name: name(path, text),
            depth: Path::new(path).components().count().saturating_sub(1),
        })
        .collect();
    let path = selected.filter(|p| !p.is_empty()).unwrap_or("MEMORY.md");
    let text = contents
        .get(path)
        .context("Memory file is unavailable or refused")?
        .clone();
    let title = files
        .iter()
        .find(|f| f.path == path)
        .map(|f| f.name.clone())
        .unwrap_or_else(|| "Memory".into());
    let recent = history(&root, home, &contents.keys().cloned().collect());
    let (links, links_capped) = links(&text, &files);
    Ok(View {
        path: path.into(),
        title,
        links,
        text,
        files,
        recent,
        truncated: budget.truncated || links_capped,
    })
}
pub fn configured(selected: Option<&str>) -> Result<View> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME unavailable")?;
    let config = crate::app::keys::config_path()
        .and_then(|p| fs::read_to_string(p).ok())
        .unwrap_or_default();
    view(&crate::find::memory_dir(&config, &home), &home, selected)
}
pub fn request(value: &serde_json::Value) -> Result<serde_json::Value> {
    ensure!(
        value
            .get("path")
            .is_none_or(|v| v.is_string() || v.is_null()),
        "invalid memory path"
    );
    let path = value["path"].as_str();
    ensure!(path.is_none_or(|p| p.len() <= 4096), "memory path too long");
    Ok(serde_json::to_value(configured(path)?)?)
}

fn history(root: &Path, home: &Path, allowed: &BTreeSet<String>) -> Option<Vec<Change>> {
    if !fs::symlink_metadata(root.join(".git")).is_ok_and(|m| m.is_file() || m.is_dir()) {
        return None;
    }
    let mut cmd = crate::child_command("git");
    cmd.args(["--no-pager", "-C"])
        .arg(root)
        .args([
            "-c",
            "core.fsmonitor=false",
            "log",
            "-64",
            "--since=14.days",
            "--no-renames",
            "--format=%x1e%cI%x1f%s",
            "--name-only",
            "-z",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    let readable = |name: &str| {
        if allowed.contains(name) {
            return true;
        }
        let relative = Path::new(name);
        let safe=!name.is_empty() && name.len()<=4096 && !name.chars().any(char::is_control)
            && relative.extension().is_some_and(|s|s.eq_ignore_ascii_case("md"))
            && relative.components().all(|c|matches!(c,std::path::Component::Normal(s) if !s.to_string_lossy().starts_with('.') && !s.to_string_lossy().to_lowercase().starts_with("id_dsa")));
        let file = root.join(relative);
        if !safe || crate::docs::denied(&file, home) {
            return false;
        }
        let mut prefix = root.to_path_buf();
        for component in relative.components() {
            prefix.push(component);
            if fs::symlink_metadata(&prefix).is_ok_and(|m| m.is_symlink()) {
                return false;
            }
        }
        // Deleted names are metadata only; existing files must pass the scoped read.
        !crate::docs::denied(&file, home)
            && fs::symlink_metadata(file).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    };
    run_history(cmd, &readable)
}
fn run_history(mut cmd: Command, allowed: &dyn Fn(&str) -> bool) -> Option<Vec<Change>> {
    // A timeout must also close any inherited pipes held by descendants.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().ok()?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    use std::os::fd::AsRawFd;
    // SAFETY: this owned pipe remains open while its flags are changed.
    if unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut bytes = vec![];
    let mut buf = [0u8; 4096];
    let mut eof = false;
    let mut exited = false;
    let success = loop {
        match stdout.read(&mut buf) {
            Ok(0) => eof = true,
            Ok(n) => bytes.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => break false,
        }
        if bytes.len() > 64 * 1024 || Instant::now() >= deadline {
            break false;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                exited = true;
                if eof {
                    break status.success();
                }
            }
            Err(_) => break false,
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    // SAFETY: the child has its own process group, created above.
    if !success && !(exited && eof) {
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
    }
    let _ = child.wait();
    if !success {
        return None;
    }
    let raw = String::from_utf8_lossy(&bytes);
    let mut changes = vec![];
    for commit in raw.split('\x1e').skip(1).take(64) {
        let Some((head, tail)) = commit.split_once('\0') else {
            continue;
        };
        let Some((time, subject)) = head.trim().split_once('\x1f') else {
            continue;
        };
        let time = clean(time);
        let files: Vec<_> = tail
            .split('\0')
            .map(|s| s.trim_start_matches('\n'))
            .filter(|p| allowed(p))
            .map(clean)
            .collect();
        if !files.is_empty() {
            changes.push(Change {
                time,
                subject: clean(subject),
                files,
            });
        }
    }
    Some(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().expect("fixture");
        let home = temp.path().join("home");
        let root = home.join("notes");
        fs::create_dir_all(&root).expect("notes");
        fs::write(
            root.join("MEMORY.md"),
            "# Memory\n\n[[Topic]] [[guide]] [[missing]]\n",
        )
        .expect("index");
        (temp, home, root)
    }
    #[test]
    fn tree_names_links_and_no_git() {
        let (_t, home, root) = fixture();
        fs::create_dir(root.join("topics")).unwrap();
        fs::write(
            root.join("topics/guide.md"),
            "---\nname: Topic\n---\n\n# A guide\n",
        )
        .unwrap();
        let v = view(&root, &home, None).unwrap();
        assert_eq!(v.files.len(), 2);
        assert_eq!(v.links.len(), 2);
        assert!(v.links.iter().all(|l| l.path == "topics/guide.md"));
        assert!(v.recent.is_none());
        assert!(v.overview_text().contains("## Files"));
        let topic = view(&root, &home, Some("topics/guide.md")).unwrap();
        assert_eq!(topic.title, "Topic");
        assert!(!topic.overview_text().contains("## Files"));
        assert!(view(&root, &home, Some("../outside.md")).is_err());
        fs::write(root.join("guide.md"), "# Another\n").unwrap();
        let v = view(&root, &home, None).unwrap();
        assert_eq!(v.links.len(), 1, "ambiguous stems stay plain text");
        assert_eq!(v.links[0].name, "Topic");
    }
    #[test]
    fn private_paths_and_escaping_symlinks_are_not_read() {
        let (_t, home, root) = fixture();
        fs::write(root.join("credentials.md"), "PRIVATE").unwrap();
        fs::write(root.join("id_dsa.md"), "PRIVATE").unwrap();
        fs::create_dir(root.join(".hidden")).unwrap();
        fs::write(root.join(".hidden/inside.md"), "PRIVATE").unwrap();
        let outside = home.join("outside.md");
        fs::write(&outside, "PRIVATE").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape.md")).unwrap();
        std::os::unix::fs::symlink(&home, root.join("escape-dir")).unwrap();
        let v = view(&root, &home, None).unwrap();
        assert_eq!(v.files.len(), 1);
        assert!(!v.text.contains("PRIVATE"));
        for path in [
            "credentials.md",
            "id_dsa.md",
            "escape.md",
            ".hidden/inside.md",
        ] {
            assert!(view(&root, &home, Some(path)).is_err());
        }
    }
    #[test]
    fn count_depth_and_size_are_bounded() {
        let (_t, home, root) = fixture();
        for i in 0..MAX_FILES + 4 {
            fs::write(root.join(format!("note-{i:04}.md")), "topic").unwrap();
        }
        let v = view(&root, &home, None).unwrap();
        assert_eq!(v.files.len(), MAX_FILES);
        assert!(v.truncated);
        assert_eq!(v.path, "MEMORY.md");
        let (_t, home, root) = fixture();
        let deep = root.join((0..MAX_DEPTH + 2).map(|_| "level").collect::<PathBuf>());
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("deep.md"), "deep").unwrap();
        fs::write(root.join("large.md"), vec![b'x'; MAX_FILE as usize + 1]).unwrap();
        let v = view(&root, &home, None).unwrap();
        assert_eq!(v.files.len(), 1);
        assert!(v.truncated);
    }
    #[test]
    fn total_source_and_link_choices_are_bounded() {
        let (_t, home, root) = fixture();
        for i in 0..MAX_BYTES / MAX_FILE as usize + 2 {
            fs::write(
                root.join(format!("note-{i:03}.md")),
                vec![b'x'; MAX_FILE as usize],
            )
            .unwrap();
        }
        let v = view(&root, &home, None).unwrap();
        assert_eq!(v.files.len(), MAX_BYTES / MAX_FILE as usize);
        assert!(v.truncated);
        let (_t, home, root) = fixture();
        fs::write(root.join("topic.md"), "---\nname: abcdefghij\n---\nTopic").unwrap();
        let text = (0..512)
            .map(|mask| {
                let label = "abcdefghij"
                    .chars()
                    .enumerate()
                    .map(|(i, c)| {
                        if mask & (1 << i) != 0 {
                            c.to_ascii_uppercase()
                        } else {
                            c
                        }
                    })
                    .collect::<String>();
                format!("[[{label}]] ")
            })
            .collect::<String>();
        fs::write(root.join("MEMORY.md"), text).unwrap();
        let v = view(&root, &home, None).unwrap();
        assert_eq!(v.links.len(), MAX_FILES);
        assert!(v.truncated);
    }
    #[test]
    fn a_parent_repository_is_not_the_memory_repository() {
        let (_temp, home, root) = fixture();
        let status = crate::child_command("git")
            .arg("-C")
            .arg(&home)
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(status.success());
        assert!(view(&root, &home, None).unwrap().recent.is_none());
    }
    #[test]
    fn history_records_stay_bounded_even_with_extra_separators() {
        let mut cmd = crate::child_command("/bin/sh");
        cmd.args(["-c","i=0; while [ $i -lt 70 ]; do printf '\\0362000-01-01T00:00:00Z\\037Example\\0\\nMEMORY.md\\0'; i=$((i+1)); done"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        assert_eq!(run_history(cmd, &|p| p == "MEMORY.md").unwrap().len(), 64);
    }
    #[test]
    fn history_deadline_kills_a_child_holding_the_pipe() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("marker");
        let mut cmd = crate::child_command("/bin/sh");
        cmd.args(["-c", "(sleep 2; echo alive > \"$MARKER\") & echo x; wait"])
            .env("MARKER", &marker)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let before = Instant::now();
        assert!(run_history(cmd, &|_| false).is_none());
        assert!(before.elapsed() < Duration::from_secs(3));
        std::thread::sleep(Duration::from_millis(1300));
        assert!(!marker.exists(), "a descendant survived the deadline");
    }
    #[test]
    fn recent_changes_only_show_readable_files() {
        let (_t, home, root) = fixture();
        let git = |args: &[&str]| {
            let out = crate::child_command("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .output()
                .unwrap();
            assert!(out.status.success(), "git fixture");
        };
        git(&["init", "-q"]);
        fs::write(root.join("old.md"), "An outdated note").unwrap();
        fs::write(root.join("credentials.md"), "PRIVATE").unwrap();
        git(&["add", "MEMORY.md", "old.md", "credentials.md"]);
        git(&[
            "-c",
            "user.name=Example",
            "-c",
            "user.email=user@example.invalid",
            "commit",
            "-qm",
            "Add memory index",
        ]);
        fs::rename(root.join("old.md"), home.join("retired.md")).unwrap();
        fs::rename(root.join("credentials.md"), home.join("retired-private.md")).unwrap();
        git(&["add", "-u"]);
        git(&[
            "-c",
            "user.name=Example",
            "-c",
            "user.email=user@example.invalid",
            "commit",
            "-qm",
            "Remove outdated notes",
        ]);
        let before = fs::read(root.join("MEMORY.md")).unwrap();
        let v = view(&root, &home, None).unwrap();
        let recent = v.recent.unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].subject, "Remove outdated notes");
        assert_eq!(recent[0].files, vec!["old.md"]);
        assert!(
            recent
                .iter()
                .all(|c| !c.files.iter().any(|f| f.contains("credentials")))
        );
        assert_eq!(before, fs::read(root.join("MEMORY.md")).unwrap());
    }
}
